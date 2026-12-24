// memory-box plugin untuk OpenCode V2 (server part).
//
// Klien tipis ke memory-box server (Rust). Mendaftarkan:
//  - hook "context"  : injeksi konteks codebase+memory otomatis (hemat token)
//  - hook "prompt"   : capture pertanyaan user → episodic memory
//  - hook "compaction": snapshot ringkasan → semantic memory
//  - tools memory.*  : search / save / graph
//
// Catatan implementasi (dari node_modules/@opencode/plugin + @opencode/schema 2.3.0):
//  - Plugin = { id, setup }; Plugin.define hanyalah identity → default export
//    objek polos agar tidak butuh resolv modul (box ini tanpa node).
//  - SessionPrompt.prompt = { text, ... } (PromptInput.Prompt).
//  - SessionContext = { system: SystemPart[], messages: Message[], options }.
//    SystemPart = { type: "text", text }.
//  - Message user/assistant: { role, content: ContentPart[] }; part teks
//    = { type: "text", text }.
//  - Tool.Info = { name, input: JSONSchema, description, execute(input, ctx),
//    options: { namespace?, codemode? } }; Result = { content?: string, ... }.
//
// Semua jaringan gagal-aman: kegagalan server tidak pernah memutus sesi.

const SERVER_DEFAULT = "http://127.0.0.1:7412"
const INJECT_CHAR_BUDGET = 4000
const TOOL_RESULT_CHAR_CAP = 8000
const FETCH_TIMEOUT_MS = 5000

async function post(url, body, timeoutMs = FETCH_TIMEOUT_MS, token = "") {
  try {
    const res = await fetch(url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        ...(token ? { authorization: `Bearer ${token}` } : {}),
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    })
    if (!res.ok) return null
    return await res.json()
  } catch {
    return null
  }
}

/** Part teks bisa di `text` (PromptInput), `content[]` (Message), atau `parts`. */
function extractText(msg) {
  if (!msg || typeof msg !== "object") return ""
  if (typeof msg.text === "string") return msg.text
  const list = Array.isArray(msg.content) ? msg.content : Array.isArray(msg.parts) ? msg.parts : []
  return list
    .map((p) => (p && typeof p.text === "string" ? p.text : ""))
    .filter(Boolean)
    .join(" ")
}

function lastUserText(messages) {
  if (!Array.isArray(messages)) return ""
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i]
    if (m && (m.role === "user" || m.type === "user")) {
      const t = extractText(m).trim()
      if (t) return t
    }
  }
  return ""
}

export default {
  id: "memory-box",
  async setup(ctx) {
    const opts = ctx.options ?? {}
    const server =
      (typeof opts.server === "string" && opts.server) ||
      process.env.MEMORYBOX_URL ||
      SERVER_DEFAULT
    const autoInject = opts.autoInject !== false
    const token = (typeof opts.token === "string" && opts.token) ||
      process.env.MEMORYBOX_TOKEN || ""
    const alias = (typeof opts.alias === "string" && opts.alias) ||
      process.env.MEMORYBOX_ALIAS || ""

    // Scoped tokens require agent_id/session_id on memory writes.
    const agentID = (typeof opts.agentID === "string" && opts.agentID) ||
      process.env.MEMORYBOX_AGENT_ID || "opencode"
    const sessionID = (typeof opts.sessionID === "string" && opts.sessionID) ||
      process.env.MEMORYBOX_SESSION_ID || `opencode-${Date.now().toString(36)}`

    const directory =
      (typeof opts.projectPath === "string" && opts.projectPath) ||
      process.env.MEMORYBOX_PROJECT ||
      ctx.location?.project?.canonical ||
      ctx.location?.directory ||
      ""
    if (!directory) return

    // buka project di server (idempotent)
    const opened = await post(
      `${server}/v1/projects/open`,
      alias ? { alias, path: directory } : { path: directory },
      FETCH_TIMEOUT_MS,
      token,
    )
    const projectID = opened?.project_id
    if (!projectID) {
      console.warn("[memory-box] server tidak tersedia; plugin pasif")
      return
    }
    console.log(`[memory-box] project ${projectID} (${directory})`)

    const retrieve = async (query, k) =>
      post(`${server}/v1/retrieve`, { project_id: projectID, query, k }, FETCH_TIMEOUT_MS, token)

    const remember = async (kind, text, metadata, extra = {}) =>
      post(
        `${server}/v1/memory/write`,
        { project_id: projectID, kind, text, metadata, agent_id: agentID, session_id: sessionID, ...extra },
        8000,
        token,
      )

    // #70: resume state. pendingResume holds the compaction checkpoint
    // text for one-time injection on the next context hook; lastCheckpoint
    // tracks id+text per task key ("" = session default) for supersede.
    const pendingResume = new Map()
    const lastCheckpoint = new Map()

    // Dedupe injeksi context: query hook berasal dari teks user terakhir,
    // yang sama untuk semua dispatch dalam satu tool-loop (agent bisa
    // belasan dispatch per prompt). Tanpa dedupe ini blok yang identik
    // di-push ulang di setiap dispatch — boros token input, dan menumpuk
    // permanen bila runtime menyimpan system part ke riwayat sesi.
    let lastInjectedKey = ""
    const injectionKey = (query, hits, lessons) => {
      const raw = query + "\n" +
        hits.map((h) => `${h.id ?? ""}:${h.path ?? ""}:${h.start_line ?? ""}`).join(",") + "\n" +
        lessons.join("\n")
      let h = 5381
      for (let i = 0; i < raw.length; i++) h = ((h << 5) + h + raw.charCodeAt(i)) >>> 0
      return String(h) + ":" + raw.length
    }

    /** Baris-baris bermakna dari tail transkrip untuk ekstraksi deterministik. */
    const deterministicLines = (tail, max = 6) =>
      tail
        .split("\n")
        .map((l) => l.trim())
        .filter((l) => l.length > 20 && !l.startsWith("#"))
        .slice(0, max)

    /**
     * Checkpoint terstruktur deterministik — fallback bila distilasi LLM
     * tidak tersedia/gagal, agar resume pasca-compaction tidak hilang
     * diam-diam. Isi diekstrak dari tail; selalu ditandai sebagai hasil
     * ekstraksi otomatis untuk diverifikasi agent sebelum dipakai.
     */
    const fallbackCheckpointText = (tail) => {
      const lines = deterministicLines(tail, 6)
      if (!lines.length) return ""
      const files = [...new Set(tail.match(/[\w./-]+\.(?:rs|ts|tsx|js|mjs|py|toml|md)\b/g) || [])].slice(0, 8)
      return [
        "GOAL: (checkpoint otomatis dari tail transkrip — distilasi LLM tidak tersedia; verifikasi sebelum memakai)",
        "DECISIONS:",
        ...lines.map((l) => "- " + l.slice(0, 240)),
        "FILES: " + (files.length ? files.join(", ") : "-"),
        "VERIFIED: -",
        "DEAD_ENDS: -",
        "NEXT: lanjutkan dari konteks terakhir; verifikasi checkpoint ini sebelum memakai",
        "OPEN: -",
      ].join("\n").slice(0, 2000)
    }

    /** Pelajaran prosedural deterministik — fallback distill tanpa LLM. */
    const fallbackLessonsText = (tail) => {
      const lines = deterministicLines(tail, 6)
      if (!lines.length) return ""
      return lines.map((l) => "- " + l.slice(0, 240)).join("\n").slice(0, 2000)
    }

    /** Distilasi transkrip → pelajaran prosedural (self-learning skill). */
    const distill = async (tail) => {
      // model distill bisa diarahkan via env (format providerID/modelID)
      // agar tidak tergantung model sesi — penting saat kuota model
      // sesi habis atau model sesi terlalu besar untuk tugas ini.
      const raw = String(globalThis.process?.env?.MEMORYBOX_DISTILL_MODEL ?? "").trim()
      const modelOpt = raw.includes("/") && !raw.startsWith("/")
        ? (() => {
            const i = raw.indexOf("/")
            return { providerID: raw.slice(0, i), id: raw.slice(i + 1) }
          })()
        : undefined
      const saveFallback = async () => {
        const text = fallbackLessonsText(tail)
        if (!text) return { saved: false, text }
        const res = await remember("procedural", text, { source: "compaction-distill-fallback", ts: Date.now() })
        if (!res?.id) console.warn("[memory-box] distill: fallback tidak tersimpan (server tidak merespons)")
        return { saved: !!res?.id, text }
      }
      try {
        // MODE MOCK: uji seluruh rantai (compaction → tulis → injeksi)
        // tanpa LLM — berguna saat kuota generate habis. Output tetap
        // berbentuk bullet agar jalur penyimpanan identik dengan mode LLM.
        if (String(globalThis.process?.env?.MEMORYBOX_DISTILL_MODE ?? "") === "mock") {
          const text = fallbackLessonsText(tail)
          if (!text) return { saved: false, text }
          const res = await remember("procedural", text, { source: "compaction-distill-mock", ts: Date.now() })
          if (!res?.id) console.warn("[memory-box] distill (mock): tidak tersimpan (server tidak merespons)")
          return { saved: !!res?.id, text }
        }
        // runtime 2.0.24: ctx.experimental hanya punya terminal;
        // generate.text tersedia sebagai ctx.generate.text (alias top-level).
        const gen = ctx.experimental?.generate?.text ?? ctx.generate?.text
        if (!gen) {
          console.warn("[memory-box] distill: generate.text tidak tersedia di runtime; memakai fallback deterministik")
          return await saveFallback()
        }
        const g = await gen({
          ...(modelOpt ? { model: modelOpt } : {}),
          prompt:
            "Kamu mengekstrak 'pelajaran' dari sesi coding untuk memory jangka panjang.\n" +
            "Dari transkrip berikut, tulis HANYA keputusan/pola/langkah yang bisa dipakai ulang di masa depan.\n" +
            "Format: bullet singkat (maksimal 6 baris), tanpa basa-basi. " +
            "Jika tidak ada yang berharga, tulis persis: NONE\n\n" +
            "Transkrip:\n" + tail.slice(0, 6000),
        })
        const text = (g?.text ?? "").trim()
        if (!text || text === "NONE" || text.toUpperCase().includes("NONE")) {
          return { saved: false, text }
        }
        const res = await remember("procedural", text.slice(0, 2000), {
          source: "compaction-distill",
          ts: Date.now(),
        })
        if (!res?.id) console.warn("[memory-box] distill: tidak tersimpan (server tidak merespons)")
        return { saved: !!res?.id, text }
      } catch (e) {
        console.warn(`[memory-box] distill: generate gagal (${e}); memakai fallback deterministik`)
        return await saveFallback()
      }
    }

    /**
     * Checkpoint distilasi terstruktur (#70): state task untuk resume
     * pasca-compaction — bukan pelajaran lintas sesi (itu distill()).
     * Disimpan sebagai episodic + metadata source; sukses → antri untuk
     * injeksi sekali di context hook berikutnya.
     */
    const checkpointDistill = async (tail) => {
      const raw = String(globalThis.process?.env?.MEMORYBOX_DISTILL_MODEL ?? "").trim()
      const modelOpt = raw.includes("/") && !raw.startsWith("/")
        ? (() => {
            const i = raw.indexOf("/")
            return { providerID: raw.slice(0, i), id: raw.slice(i + 1) }
          })()
        : undefined
      try {
        let text
        let source = "compaction-checkpoint"
        if (String(globalThis.process?.env?.MEMORYBOX_DISTILL_MODE ?? "") === "mock") {
          text = fallbackCheckpointText(tail)
          if (!text) {
            console.warn("[memory-box] compaction checkpoint (mock): tail tidak memuat baris yang bisa diekstrak")
            return { saved: false }
          }
        } else {
          const gen = ctx.experimental?.generate?.text ?? ctx.generate?.text
          if (!gen) {
            console.warn("[memory-box] compaction checkpoint: generate.text tidak tersedia di runtime; memakai fallback deterministik")
            text = fallbackCheckpointText(tail)
            source = "compaction-checkpoint-fallback"
          } else {
            try {
              const g = await gen({
                ...(modelOpt ? { model: modelOpt } : {}),
                prompt:
                  "Kamu membuat CHECKPOINT state task dari transkrip sesi coding yang baru saja dikompaksi, agar sesi berikutnya bisa lanjut tanpa mengulang eksplorasi.\n" +
                  "Tulis HANYA dalam format berikut (baris kosong boleh dilewati):\n" +
                  "GOAL: <satu baris tujuan task>\n" +
                  "DECISIONS: <keputusan penting, maks 4 bullet>\n" +
                  "FILES: <file yang disentuh/dibaca penting, path:line bila tahu>\n" +
                  "VERIFIED: <perintah/test yang sudah lolos>\n" +
                  "DEAD_ENDS: <yang sudah dicoba dan gagal — jangan ulangi>\n" +
                  "NEXT: <langkah berikutnya yang konkret, satu saja>\n" +
                  "OPEN: <pertanyaan terbuka>\n" +
                  "Maksimal ~1500 karakter, tanpa basa-basi.\n\nTranskrip:\n" + tail.slice(0, 12000),
              })
              text = (g?.text ?? "").trim().slice(0, 2000)
              if (!text) {
                console.warn("[memory-box] compaction checkpoint: hasil generate kosong; memakai fallback deterministik")
                text = fallbackCheckpointText(tail)
                source = "compaction-checkpoint-fallback"
              }
            } catch (e) {
              console.warn(`[memory-box] compaction checkpoint: generate gagal (${e}); memakai fallback deterministik`)
              text = fallbackCheckpointText(tail)
              source = "compaction-checkpoint-fallback"
            }
          }
          if (!text) {
            console.warn("[memory-box] compaction checkpoint: tail tidak memuat baris yang bisa diekstrak; tidak ada yang disimpan")
            return { saved: false }
          }
        }
        const prev = lastCheckpoint.get("")
        const res = await remember(
          "episodic",
          text,
          { source, ts: Date.now() },
          prev?.id ? { superseded_by: prev.id } : {},
        )
        if (!res?.id) {
          console.warn("[memory-box] compaction checkpoint: server tidak merespons; checkpoint tidak tersimpan")
          return { saved: false }
        }
        lastCheckpoint.set("", { id: res.id, text })
        pendingResume.set(sessionID, text)
        return { saved: true, text }
      } catch (e) {
        console.warn(`[memory-box] compaction checkpoint: gagal (${e})`)
        return { saved: false }
      }
    }

    // ---- hook: prompt → episodic ----
    await ctx.session.hook("prompt", (event) => {
      const text = event.prompt?.text?.trim()
      if (text && text.length > 8) {
        void remember("episodic", text.slice(0, 2000))
      }
    })

    // ---- hook: context → injeksi otomatis ----
    if (autoInject) {
      await ctx.session.hook("context", async (event) => {
        // #70: resume injection — checkpoint pasca-compaction disuntikkan
        // tepat sekali, sebelum injeksi codebase normal.
        if (pendingResume.has(sessionID)) {
          const ckpt = pendingResume.get(sessionID)
          pendingResume.delete(sessionID)
          event.system.push({
            type: "text",
            text:
              `<memory-box-resume>\nCheckpoint task (hasil compaction sesi ini; verifikasi sebelum pakai, jangan ulangi DEAD_ENDS):\n\n${ckpt}\n</memory-box-resume>`,
          })
        }
        const query = lastUserText(event.messages)
        if (!query) return
        // konteks codebase + pelajaran prosedural yang tersimpan
        const [res, proc] = await Promise.all([
          retrieve(query, 3),
          post(`${server}/v1/memory/search`, {
            project_id: projectID,
            kind: "procedural",
            query,
            k: 2,
            agent_id: agentID,
            session_id: sessionID,
          }, FETCH_TIMEOUT_MS, token),
        ])
        const hits = res?.hits ?? []
        const lessons = (proc?.hits ?? []).map((h) => h.text)
        if (!hits.length && !lessons.length) return
        let budget = INJECT_CHAR_BUDGET
        const lines = []
        for (const h of hits) {
          const head = `# ${h.path}:${h.start_line ?? 0}\n${h.content}`
          if (head.length > budget) break
          budget -= head.length + 2
          lines.push(head)
        }
        if (lessons.length && budget > 400) {
          lines.push(
            "# Pelajaran tersimpan (memory-box, hasil distilasi sesi sebelumnya)\n" +
              lessons.map((t) => "- " + t).join("\n"),
          )
        }
        if (!lines.length) return
        const block =
          `<memory-box project="${projectID}">\n` +
          "Konteks codebase yang relevan (hasil retrieval; verifikasi sebelum pakai):\n\n" +
          lines.join("\n\n") +
          "\n</memory-box>"
        const key = injectionKey(query, hits, lessons)
        if (key === lastInjectedKey) return
        lastInjectedKey = key
        event.system.push({
          type: "text",
          text: block,
        })
      })
    }

    // ---- hook: compaction → checkpoint task + distilasi prosedural ----
    // #70: artefak resume adalah checkpoint terstruktur (episodic), BUKAN
    // dump mentah 8 pesan terakhir. Distilasi pelajaran tetap berjalan.
    await ctx.session.hook("compaction", (event) => {
      try {
        const tail = (event.messages ?? [])
          .slice(-24)
          .map((m) => extractText(m))
          .filter(Boolean)
          .join("\n")
        if (tail.length > 32) {
          void checkpointDistill(tail)
          void distill(tail)
        } else {
          console.warn(`[memory-box] compaction: tail transkrip terlalu pendek (${tail.length} karakter); checkpoint/distill dilewati`)
        }
      } catch (e) {
        // Gagal-aman untuk sesi, tetapi jangan senyap: kegagalan di sini
        // berarti checkpoint/resume hilang tanpa jejak di log sesi.
        console.warn(`[memory-box] compaction hook gagal (${e})`)
      }
    })

    // ---- tools ----
    await ctx.tool.transform((editor) => {
      editor.namespace({
        name: "memory",
        description: "Pencarian codebase & memory jangka panjang (memory-box server)",
      })

      editor.add({
        name: "search",
        description:
          "Cari konteks codebase + memory via hybrid retrieval (FTS + vector + RRF). PAKAI INI SEBELUM grep/read berulang.",
        input: {
          type: "object",
          properties: {
            query: { type: "string", description: "pertanyaan atau kata kunci" },
            k: { type: "integer", description: "jumlah hasil (default 5)" },
          },
          required: ["query"],
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const { query, k } = input
          const res = await retrieve(query, Math.min(Math.max(k ?? 5, 1), 20))
          if (!res) return { content: "memory-box server tidak merespons" }
          const hits = res.hits ?? []
          if (!hits.length) return { content: "tidak ada hasil" }
          const body = hits
            .map((h) => `## ${h.path}:${h.start_line ?? 0}\n${h.content}`)
            .join("\n\n")
          // Hasil tool masuk transcript permanen — batasi total karakter
          // agar satu panggilan tidak mendump belasan chunk ke konteks.
          const capped = body.length > TOOL_RESULT_CHAR_CAP
            ? body.slice(0, TOOL_RESULT_CHAR_CAP) +
              "\n[dipotong: hasil melebihi " + TOOL_RESULT_CHAR_CAP + " karakter; perhalus query atau kurangi k]"
            : body
          return { content: capped }
        },
      })

      editor.add({
        name: "save",
        description: "Simpan fakta/keputusan/langkah ke memory jangka panjang",
        input: {
          type: "object",
          properties: {
            text: { type: "string", description: "fakta/keputusan/langkah" },
            kind: {
              type: "string",
              description: "episodic | semantic | procedural (default semantic)",
            },
            task: {
              type: "string",
              description: "id task/issue (mis. hakobackend#257) — disimpan sebagai task_id top-level (filterable di server, #71)",
            },
          },
          required: ["text"],
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const { text, kind, task } = input
          const res = await remember(
            kind ?? "semantic",
            text,
            task ? { task_id: task } : undefined,
            task ? { task_id: task } : {},
          )
          return { content: res ? `tersimpan: ${JSON.stringify(res)}` : "gagal simpan" }
        },
      })

      editor.add({
        name: "checkpoint",
        description:
          "Simpan checkpoint state task (#70): goal/keputusan/file terverifikasi/dead-ends/next-step ringkas. Dipakai ulang sesudah compaction lewat resume. Task opsional; checkpoint per task saling supersede.",
        input: {
          type: "object",
          properties: {
            text: { type: "string", description: "isi checkpoint (terstruktur, ringkas)" },
            task: { type: "string", description: "id task/issue (mis. hakobackend#257)" },
          },
          required: ["text"],
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const taskKey = typeof input.task === "string" ? input.task : ""
          const prev = lastCheckpoint.get(taskKey)
          const text = String(input.text ?? "").slice(0, 8000)
          const res = await remember(
            "episodic",
            text,
            { source: "checkpoint", ts: Date.now(), ...(input.task ? { task_id: input.task } : {}) },
            {
              ...(prev?.id ? { superseded_by: prev.id } : {}),
              ...(input.task ? { task_id: input.task } : {}),
            },
          )
          if (res?.id) lastCheckpoint.set(taskKey, { id: res.id, text: text.slice(0, 2000) })
          return { content: res ? `tersimpan: ${JSON.stringify(res)}` : "gagal simpan" }
        },
      })

      editor.add({
        name: "resume",
        description:
          "Ambil checkpoint task terakhir (#70) untuk melanjutkan kerja setelah compaction/resume sesi. Tanpa argumen = checkpoint sesi terakhir.",
        input: {
          type: "object",
          properties: {
            task: { type: "string", description: "id task/issue (mis. hakobackend#257)" },
          },
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const taskKey = typeof input?.task === "string" ? input.task : ""
          const local = lastCheckpoint.get(taskKey)
          if (local?.text) return { content: local.text }
          const res = await post(
            `${server}/v1/memory/search`,
            {
              project_id: projectID,
              kind: "episodic",
              query: "CHECKPOINT GOAL NEXT DEAD_ENDS",
              k: 3,
              agent_id: agentID,
              session_id: sessionID,
              // #71: server-side task filter (pushdown) when a task is given.
              ...(taskKey ? { task_id: taskKey } : {}),
            },
            FETCH_TIMEOUT_MS,
            token,
          )
          const hit = res?.hits?.[0]
          return { content: hit?.text ?? "tidak ada checkpoint" }
        },
      })

      editor.add({
        name: "distill",
        description:
          "Distil teks/keputusan/pola dari sesi menjadi pelajaran prosedural yang tersimpan otomatis di memory jangka panjang (self-learning).",
        input: {
          type: "object",
          properties: {
            text: { type: "string", description: "transkrip/keputusan/pola yang mau didistil" },
          },
          required: ["text"],
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const { text } = input
          if (!text || text.length < 32) return { content: "terlalu pendek untuk didistil" }
          const out = await distill(text)
          return {
            content: out.saved
              ? `tersimpan sebagai pelajaran:\n${out.text}`
              : `tidak tersimpan (${out.error ?? "kosong/NONE"}): ${out.text ?? ""}`,
          }
        },
      })

      editor.add({
        name: "graph",
        description:
          "Ambil subgraph konteks di sekitar simbol: siapa memanggil apa, dependensi, dan chunk kodenya. Seed bisa nama simbol (mis. \"scan\") atau \"symbols/<id>\".",
        input: {
          type: "object",
          properties: {
            seed: { type: "string", description: "nama simbol (mis. scan) atau collection/id" },
            hops: { type: "integer", description: "jarak lompatan (default 2, max 8)" },
          },
          required: ["seed"],
          additionalProperties: false,
        },
        options: { namespace: "memory", codemode: true },
        execute: async (input) => {
          const { seed, hops } = input
          let resolved = seed
          if (!seed.includes("/")) {
            // seed = nama simbol → resolve ke symbols/<id>
            const lk = await post(`${server}/v1/symbols/lookup`, {
              project_id: projectID,
              name: seed,
              k: 5,
            }, FETCH_TIMEOUT_MS, token)
            const hit = lk?.hits?.[0]
            if (!hit) return { content: `simbol "${seed}" tidak ditemukan` }
            resolved = `symbols/${hit.id}`
          }
          const res = await post(`${server}/v1/graph/context`, {
            project_id: projectID,
            seed: resolved,
            hops,
          }, FETCH_TIMEOUT_MS, token)
          if (!res) return { content: "memory-box server tidak merespons" }
          // node bisa simbol/chunk; hop via koleksi edge disajikan sebagai
          // node edge-doc yang membawa _from/_to ({"__ref__": "col/id"}).
          const nodes = res.nodes ?? []
          const docById = {}
          for (const n of nodes) docById[`${n.collection}/${n.id}`] = n.doc ?? {}
          const deref = (x) =>
            x && typeof x === "object" && typeof x.__ref__ === "string" ? x.__ref__ : x
          const nameOf = (ref) => {
            const doc = docById[ref]
            if (!doc) return ref
            const col = String(ref).split("/")[0]
            if (col === "symbols")
              return `${doc.name ?? ""} [${doc.kind ?? "?"}] ${doc.path ?? ""}:${doc.start_line ?? ""}`
            if (col === "chunks") return `${doc.path ?? ""}:${doc.start_line ?? 0}`
            return ref
          }
          const lines = []
          for (const e of res.edges ?? []) {
            const fd = docById[e.from]
            if (fd && fd._from) {
              lines.push(
                `${nameOf(deref(fd._from))} -> ${nameOf(deref(fd._to))}${fd.kind ? ` (${fd.kind})` : ""}`,
              )
            } else {
              lines.push(`${nameOf(e.from)} -> ${nameOf(e.to)}`)
            }
          }
          const header = `subgraph dari ${resolved}: ${nodes.length} node, ${lines.length} edge`
          return { content: `${header}\n${lines.join("\n")}` }
        },
      })

      // [UJI] pemicu compaction manual (aktif hanya dengan MEMORYBOX_TEST_TOOLS=1)
      if (String(globalThis.process?.env?.MEMORYBOX_TEST_TOOLS ?? "") === "1") {
        editor.add({
          name: "compactionTest",
          description: "[UJI] Memicu compaction sesi secara manual untuk menguji hook compaction memory-box.",
          input: { type: "object", properties: {}, additionalProperties: false },
          options: { namespace: "memory", codemode: true },
          execute: async (_input, context) => {
            await ctx.session.compact({ sessionID: context.sessionID })
            return { content: "compaction diminta" }
          },
        })
      }
    })
  },
}
