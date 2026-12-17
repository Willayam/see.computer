(() => {
  const tauri = window.__TAURI__;
  let items = [];
  let versions = {};
  let loading = null;
  let pending = false;
  const requestedDownloads = new Set();
  const $ = (sel, root = document) => root.querySelector(sel);
  const params = new URLSearchParams(location.search);
  const DAY_MS = 24 * 60 * 60 * 1000;
  const mediaUrl = (path) => esc(tauri.core.convertFileSrc(path));

  const GLYPH = {
    take: '<svg viewBox="0 0 16 16"><rect x="1.5" y="3.5" width="9" height="9" rx="2"/><path d="M10.5 7 14.5 5v6l-4-2"/></svg>',
    meeting: '<svg viewBox="0 0 16 16"><circle cx="5.5" cy="5.5" r="2.5"/><circle cx="11" cy="6" r="2"/><path d="M1.5 13.5c.4-2.6 2-4 4-4s3.6 1.4 4 4M9.5 9.8c1.9 0 3.6 1 4.5 3.7"/></svg>',
  };
  const ICON = {
    sparkle: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="m8 2 1.5 4.5L14 8l-4.5 1.5L8 14l-1.5-4.5L2 8l4.5-1.5z"/></svg>',
    copy: '<svg viewBox="0 0 16 16"><rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/><path d="M10.5 5.5v-2a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2"/></svg>',
    check: '<svg viewBox="0 0 16 16"><path d="m3 8.5 3 3 7-7"/></svg>',
    finder: '<svg viewBox="0 0 16 16"><path d="M2 4.5A1.5 1.5 0 0 1 3.5 3h3l1.5 1.5h4.5A1.5 1.5 0 0 1 14 6v6a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 12z"/></svg>',
    link: '<svg viewBox="0 0 16 16"><path d="M6.5 9.5a3 3 0 0 0 4.2 0l2-2a3 3 0 0 0-4.2-4.2l-1 1"/><path d="M9.5 6.5a3 3 0 0 0-4.2 0l-2 2a3 3 0 0 0 4.2 4.2l1-1"/></svg>',
    rec: '<svg viewBox="0 0 16 16"><circle cx="8" cy="8" r="3" fill="currentColor" stroke="none"/><circle cx="8" cy="8" r="6"/></svg>',
    spin: '<svg viewBox="0 0 16 16"><path d="M8 2a6 6 0 1 1-4.2 1.7"/></svg>',
    warn: '<svg viewBox="0 0 16 16"><path d="M8 2.5 14 13H2z"/><path d="M8 6.5v3M8 11.3v.2"/></svg>',
    edit: '<svg viewBox="0 0 16 16"><path d="M10.5 3 13 5.5 6 12.5H3.5V10z"/><path d="M9 4.5 11.5 7"/></svg>',
    plus: '<svg viewBox="0 0 16 16"><path d="M8 3v10M3 8h10"/></svg>',
    minus: '<svg viewBox="0 0 16 16"><path d="M3 8h10"/></svg>',
    retry: '<svg viewBox="0 0 16 16"><path d="M13 8a5 5 0 1 1-1.5-3.6"/><path d="M12 2v3h-3"/></svg>',
  };

  let kind = "all";
  let query = "";
  // Until the first load answers, the panes say so instead of sitting empty.
  let loaded = false;
  let currentId = null;
  // The transcript line being fixed, and the text typed so far, which a
  // reload must not throw away.
  let editing = null; // { id, idx, draft, error }
  let target = null; // { id, startMs }: a line opened from the Dictionary
  const dictionary = () => (kind === "dictionary" ? window.seeDictionary : null);
  // The statistics page, which the sidebar's footer opens.
  const WORDS = "words";
  const known = (id) => id === WORDS || items.some((item) => item.id === id);

  let zone, formatters;
  let renderedDay;
  function updateCalendar() {
    const currentZone = new Intl.DateTimeFormat().resolvedOptions().timeZone;
    const day = new Date().toDateString();
    if (currentZone === zone && renderedDay === day) return false;
    if (currentZone !== zone || !formatters) {
      zone = currentZone;
      versions = {};
      const make = (locale, options) => new Intl.DateTimeFormat(locale, { ...options, timeZone: zone });
      formatters = {
        day: make("en-US", { weekday: "short", month: "short", day: "numeric" }),
        clock: make("en-GB", { hour: "2-digit", minute: "2-digit" }),
        clockS: make("en-GB", { hour: "2-digit", minute: "2-digit", second: "2-digit" }),
        long: make("en-US", { weekday: "long", month: "long", day: "numeric" }),
      };
    }
    renderedDay = day;
    return true;
  }
  updateCalendar();
  function format(key, ms) {
    const d = new Date(ms);
    return Number.isFinite(d.getTime()) ? formatters[key].format(d) : "Invalid Date";
  }
  const fmt = {
    day(ms) {
      const d = new Date(ms), now = new Date();
      const sameDay = (a, b) => a.toDateString() === b.toDateString();
      if (sameDay(d, now)) return "Today";
      const y = new Date(now); y.setDate(now.getDate() - 1);
      if (sameDay(d, y)) return "Yesterday";
      return format("day", ms);
    },
    clock(ms) { return format("clock", ms); },
    clockS(ms) { return format("clockS", ms); },
    long(ms) { return format("long", ms); },
    dur(ms) {
      if (ms == null) return "";
      const s = Math.round(ms / 1000), h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
      return h ? `${h}:${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}` : `${m}:${String(r).padStart(2, "0")}`;
    },
    offset(ms) {
      const s = Math.floor(ms / 1000), h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
      return (h ? `${h}:` : "") + `${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
    },
  };

  const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

  const matches = (text) => text.toLowerCase().includes(query.trim().toLowerCase());
  function visible() {
    return items.filter((i) => (kind === "all" || i.kind === kind) &&
      (!query.trim() || matches(i.title) || i.lines.some((l) => matches(l.text))));
  }

  // The day's dictations lead it. What was recorded that day follows.
  function inOrder(list) {
    const day = new Map(list.map((i) => [i, new Date(i.at).setHours(0, 0, 0, 0)]));
    return list.sort((a, b) => day.get(b) - day.get(a) ||
      (b.kind === "dictation") - (a.kind === "dictation") || b.at - a.at);
  }
  // The dictation that was said last, which is what people come to copy.
  const newest = () => items.find((i) => i.kind === "dictation" && i.lines.length);

  function rowSub(i) {
    if (i.state === "cloud") return "Downloading from iCloud…";
    if (i.kind === "dictation") return (query.trim() && i.lines.findLast((l) => matches(l.text)) || i.lines.at(-1))?.text ?? "";
    if (i.state === "recording") return "Recording…";
    if (i.state === "transcribing") return "Transcribing…";
    if (i.state === "failed") return i.error || "Transcription failed";
    return [`${fmt.day(i.at)}, ${fmt.clock(i.at)}`, fmt.dur(i.durationMs)].filter(Boolean).join(" · ");
  }

  function renderList() {
    $("#kinds").hidden = !items.some((i) => i.kind !== "dictation");
    if (dictionary()) return dictionary().renderList();
    const list = $("#list");
    const rows = visible();
    list.innerHTML = "";
    for (const i of rows) {
      const el = $("#t-row").content.firstElementChild.cloneNode(true);
      el.dataset.id = i.id;
      el.classList.toggle("is-on", i.id === currentId);
      el.classList.toggle("is-live", i.state === "recording");
      $(".row-title", el).textContent = i.kind === "dictation" ? fmt.day(i.at) : i.title;
      $(".row-sub", el).textContent = rowSub(i);
      const mark = $(".row-mark", el);
      mark.classList.add("is-kind");
      mark.innerHTML = GLYPH[i.kind] ?? "";
      el.addEventListener("click", () => select(i.id));
      list.appendChild(el);
    }
    if (!rows.length && (items.length || !loaded)) list.innerHTML = `<div class="empty">${loaded ? "Nothing matches." : "Loading…"}</div>`;
    markFooter();
  }

  function markFooter() {
    $("#words-row").setAttribute("aria-selected", String(!dictionary() && currentId === WORDS));
  }

  function select(id) {
    if (!known(id) || id === currentId) return;
    if (id === WORDS && currentId !== WORDS) window.seeWords.open();
    currentId = id;
    const list = $("#list");
    $(".row.is-on", list)?.classList.remove("is-on");
    $(`.row[data-id="${CSS.escape(id)}"]`, list)?.classList.add("is-on");
    markFooter();
    renderDetail();
    $("#detail").scrollTop = 0;
  }

  const isRecent = (ms) => new Date().setHours(0, 0, 0, 0) - ms <= DAY_MS;
  function title(i) {
    if (i.kind === "dictation") return isRecent(i.at) ? fmt.day(i.at) : fmt.long(i.at);
    if (i.kind === "take" && i.state !== "cloud") {
      const full = i.lines.map((l) => l.text).join(" ").trim();
      if (!full) return "Screen recording";
      const sentence = full.split(/(?<=[.?!])\s/)[0];
      return sentence.length > 64 ? sentence.split(/\s+/).slice(0, 9).join(" ") + "…" : sentence;
    }
    return i.title;
  }

  function when(i) {
    if (i.kind === "dictation") return isRecent(i.at) ? fmt.long(i.at) : "";
    const parts = [fmt.long(i.at), fmt.clock(i.at)];
    if (i.state === "recording") parts.push(`${fmt.dur(Date.now() - i.at)} so far`);
    else if (i.durationMs != null) parts.push(fmt.dur(i.durationMs));
    if (i.source) parts.push(i.source);
    if (i.share?.url) parts.push("Shared");
    return parts.join(" · ");
  }

  function actions(i) {
    const a = [];
    const day = i.kind === "dictation";
    if (i.kind === "take" && i.share?.url) a.push(`<button class="act" data-act="link">${ICON.link}<span>Copy link</span></button>`);
    if (!day || i.files.markdown) a.push(`<button class="act" data-act="finder" title="Show in Finder" aria-label="Show in Finder">${ICON.finder}</button>`);
    if (i.state !== "cloud") a.push(`<button class="act${day ? "" : " is-primary"}" data-act="copy">${ICON.copy}<span>${day ? "Copy all" : "Copy"}</span></button>`);
    return a.join("");
  }

  function audio(i) {
    const tracks = i.kind === "meeting" && i.state !== "recording" ? i.media.filter((m) => m.kind === "audio") : [];
    if (!tracks.length) return "";
    return `<div class="audio">${tracks.map((m) =>
      `<div class="audio-track ${m.speaker}"><span>${m.speaker}.wav</span>${m.cloud ? '<div class="cloud-status">Downloading from iCloud</div>' : `<audio controls preload="none" src="${mediaUrl(m.path)}"></audio>`}</div>`).join("")}</div>`;
  }

  function notice(i) {
    if (i.state === "recording") return `<div class="notice rec">${ICON.rec}<div><strong>Recording this call.</strong> Lines appear a few seconds after they are said. A cleaner transcript and the audio replace them when the call ends.</div></div>`;
    if (i.state === "transcribing") return `<div class="notice">${ICON.spin}<div><strong>Transcribing ${fmt.dur(i.durationMs)} of audio.</strong> The transcript will appear here when it is ready.</div></div>`;
    if (i.state === "cloud") return `<div class="notice">${ICON.spin}<div><strong>Downloading from iCloud.</strong> macOS moved this file to iCloud to free up space on this Mac. It appears here once it downloads.</div></div>`;
    // A meeting with no end time was cut off mid-recording and has nothing to transcribe again.
    if (i.state === "failed") return `<div class="notice bad">${ICON.warn}<div><strong>Transcription failed.</strong> ${esc(i.error || "The audio is still in the folder.")}</div>${i.durationMs == null ? "" : `<button class="act" data-act="retry">${ICON.retry}<span>Try again</span></button>`}</div>`;
    return "";
  }

  // A dictation made on another Mac has no file here, so it is fixed there.
  const fixable = (i, l) => (i.kind === "dictation" ? l.file != null : i.kind === "meeting" && i.state === "done");

  function lineEl(i, l, idx) {
    const cls = ["line", `is-${i.kind}`];
    if (l.speaker) cls.push(`is-${l.speaker}`);
    if (target && target.id === i.id && target.startMs === l.startMs) cls.push("is-target");
    const time = i.kind === "dictation" ? fmt.clock(l.startMs) : fmt.offset(l.startMs);
    const speaker = l.speaker ? `<span class="speaker">${l.speaker === "you" ? "You" : "Them"}</span>` : "";
    if (editing && editing.id === i.id && editing.idx === idx) {
      cls.push("is-editing");
      return `<div class="${cls.join(" ")}" data-idx="${idx}">
        <span class="line-time">${time}</span>
        <div class="line-body">${speaker}
          <textarea class="fix" rows="3" spellcheck="true" aria-label="Fix this line">${esc(editing.draft)}</textarea>
          ${editing.error ? `<p class="fix-error" role="alert">${esc(editing.error)}</p>` : ""}
          <div class="fix-bar">
            <button class="act is-primary" data-act="fix-save">${ICON.check}<span>Save</span></button>
            <button class="act" data-act="fix-cancel"><span>Cancel</span></button>
            <span class="fix-hint">see.computer learns the spellings you fix.</span>
          </div>
        </div>
      </div>`;
    }
    const edit = fixable(i, l) ? `<button class="line-edit" data-act="fix" data-idx="${idx}" title="Fix a word" aria-label="Fix a word">${ICON.edit}</button>` : "";
    return `<div class="${cls.join(" ")}" data-idx="${idx}">
      <span class="line-time" title="${i.kind === "dictation" ? fmt.clockS(l.startMs) : ""}">${time}</span>
      <div class="line-body">${speaker}${esc(l.text)}${l.mac ? `<span class="line-mac">${esc(l.mac)}</span>` : ""}</div>
      <div class="line-tools">${edit}<button class="line-copy" data-act="copy-line" data-idx="${idx}" title="Copy" aria-label="Copy">${ICON.copy}</button></div>
    </div>`;
  }

  function newestEl(i, l, idx) {
    return `<section class="newest" data-idx="${idx}">
      <p>${esc(l.text)}</p>
      <footer>
        <span class="when">${[fmt.clock(l.startMs), l.mac && esc(l.mac)].filter(Boolean).join(" · ")}</span>
        ${fixable(i, l) ? `<button class="act" data-act="fix" data-idx="${idx}" title="Fix a word" aria-label="Fix a word">${ICON.edit}</button>` : ""}
        <button class="act is-primary" data-act="copy-line" data-idx="${idx}">${ICON.copy}<span>Copy</span></button>
      </footer>
    </section>`;
  }

  function mediaEl(m) {
    const cap = m.kind === "clip" ? `Clip at ${fmt.offset(m.atMs)} · ${fmt.dur(m.durationMs)}` : `${m.kind === "shot" ? "Screenshot" : "Frame"} at ${fmt.offset(m.atMs)}`;
    const body = m.cloud ? '<div class="cloud-placeholder">Downloading from iCloud</div>' : m.kind === "clip"
      ? `<video controls preload="metadata" ${m.poster ? `poster="${mediaUrl(m.poster)}"` : ""} src="${mediaUrl(m.path)}"></video>`
      : `<img src="${mediaUrl(m.path)}" alt="${cap}" loading="lazy">`;
    return `<div class="line is-media"><span class="line-time">${fmt.offset(m.atMs)}</span><figure class="media">${body}<figcaption>${cap}</figcaption></figure></div>`;
  }

  function lines(i) {
    if (i.state === "transcribing" || i.state === "cloud") return `<div class="skeleton"><div class="bone w85"></div><div class="bone w40"></div><div class="bone w60"></div><div class="bone w85"></div></div>`;
    const out = [];
    if (i.kind === "dictation") {
      // Newest first. Nobody scrolls to the end of a day to find what they just said.
      for (let idx = i.lines.length - 1; idx >= 0; idx--) {
        const lead = i === newest() && idx === i.lines.length - 1 && !(editing?.id === i.id && editing.idx === idx);
        out.push(lead ? newestEl(i, i.lines[idx], idx) : lineEl(i, i.lines[idx], idx));
      }
      return `<div class="lines">${out.join("")}</div>`;
    }
    const posters = new Set(i.media.filter((m) => m.kind === "clip").map((m) => m.poster));
    const media = i.media.filter((m) => m.kind !== "audio" && !(m.kind === "frame" && posters.has(m.path))).sort((a, b) => a.atMs - b.atMs);
    let mi = 0;
    i.lines.forEach((l, idx) => {
      while (mi < media.length && media[mi].atMs <= l.startMs) out.push(mediaEl(media[mi++]));
      out.push(lineEl(i, l, idx));
    });
    while (mi < media.length) out.push(mediaEl(media[mi++]));
    if (!out.length) out.push(`<div class="empty">${i.state === "recording" ? "Nothing said yet." : "No transcript."}</div>`);
    return `<div class="lines">${out.join("")}</div>`;
  }

  function updateMediaSection(current, next) {
    const wanted = new Set([...next.querySelectorAll("audio, video")].map(player => player.src));
    const players = new Map();
    for (const child of [...current.children]) {
      const src = $("audio, video", child)?.src;
      if (!wanted.has(src)) { child.remove(); continue; }
      if (!players.has(src)) players.set(src, []);
      players.get(src).push(child);
    }
    let cursor = current.firstElementChild;
    for (const child of [...next.children]) {
      const src = $("audio, video", child)?.src;
      const player = players.get(src)?.shift();
      if (player) {
        if (player !== cursor) current.insertBefore(player, cursor);
        const caption = $("figcaption", child);
        if (caption) {
          $("figcaption", player).textContent = caption.textContent;
          $(".line-time", player).textContent = $(".line-time", child).textContent;
          $("video", player).poster = $("video", child).poster;
        }
        cursor = player.nextElementSibling;
      } else current.insertBefore(child, cursor);
    }
    for (const group of players.values()) for (const unused of group) unused.remove();
  }

  let renderedId = null;
  function renderDetail() {
    if (dictionary()) return dictionary().renderDetail();
    const d = $("#detail");
    if (currentId === WORDS) return window.seeWords.renderDetail(d);
    const i = items.find((x) => x.id === currentId);
    if (!i) { d.innerHTML = `<div class="blank">${!loaded ? "Loading…" : items.length ? "" : "Dictate something and it shows up here."}</div>`; return; }
    const html = `<article class="page">
      <header class="head"><div><h1 class="title">${esc(title(i))}</h1><p class="when">${esc(when(i))}</p></div>
        <div class="bar-actions">${actions(i)}</div></header>
      ${notice(i)}
      ${audio(i)}
      ${lines(i)}
    </article>`;
    const article = $(".page", d);
    if (renderedId === i.id && article && $("audio, video", article)) {
      const template = document.createElement("template");
      template.innerHTML = html;
      const next = template.content.firstElementChild;
      const sections = [...article.children];
      for (const section of sections) {
        if (!section.matches(".lines, .audio") || !$(`.${section.className}`, next)) section.remove();
      }
      let cursor = article.firstElementChild;
      for (const child of [...next.children]) {
        if (cursor && child.className === cursor.className) {
          updateMediaSection(cursor, child);
          cursor = cursor.nextElementSibling;
        } else article.insertBefore(child, cursor);
      }
    } else d.innerHTML = html;
    renderedId = i.id;
    if (i.media.some((m) => m.cloud) && !requestedDownloads.has(i.id)) {
      requestedDownloads.add(i.id);
      const paths = i.media.flatMap((m) => [m.path, m.poster]).filter(Boolean);
      tauri.core.invoke("library_download", { paths }).catch((error) => {
        requestedDownloads.delete(i.id);
        toast(`Download failed: ${error}`);
      });
    }
    const fix = $(".fix", d);
    if (fix) {
      fix.addEventListener("input", () => { editing.draft = fix.value; });
      fix.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); saveFix(); }
        if (e.key === "Escape") { e.preventDefault(); editing = null; renderDetail(); }
      });
      fix.focus();
      fix.setSelectionRange(fix.value.length, fix.value.length);
    }
    const line = $(".line.is-editing, .line.is-target", d);
    if (line) line.scrollIntoView({ block: "center" });
  }
  $("#detail").addEventListener("click", onDetailClick);

  function onDetailClick(e) {
    const btn = e.target.closest("[data-act]");
    if (!btn) return;
    const i = items.find((x) => x.id === currentId);
    if (btn.dataset.act === "copy") copy(i.paste, btn, "Copied");
    if (btn.dataset.act === "copy-line") copy(i.lines[+btn.dataset.idx].text, btn, "Copied");
    if (btn.dataset.act === "link") copy(i.share.url, btn, "Share link copied");
    if (btn.dataset.act === "finder") reveal(i.files.markdown || i.files.folder);
    if (btn.dataset.act === "retry") retry(i, btn);
    if (btn.dataset.act === "fix") startFix(i.id, +btn.dataset.idx);
    if (btn.dataset.act === "fix-save") saveFix();
    if (btn.dataset.act === "fix-cancel") { editing = null; renderDetail(); }
  }

  function startFix(id, idx) {
    const i = items.find((x) => x.id === id);
    if (!i || !i.lines[idx]) return;
    editing = { id, idx, original: i.lines[idx].text, startMs: i.lines[idx].startMs, draft: i.lines[idx].text, error: null };
    target = null;
    renderDetail();
  }

  async function saveFix() {
    const i = items.find((x) => x.id === editing?.id);
    const line = i?.lines[editing.idx];
    if (!line) { editing = null; renderDetail(); return; }
    try {
      await tauri.core.invoke("library_fix", { id: i.kind === "dictation" ? `dictation:${line.file}` : i.id, startMs: editing.startMs, original: editing.original, edited: editing.draft });
      editing = null;
      target = { id: i.id, startMs: line.startMs };
      toast("Saved");
      await reload();
      renderDetail();
    } catch (error) {
      if (!editing) return;
      editing.error = String(error);
      await reload();
      renderDetail();
    }
  }

  async function copy(text, btn, msg) {
    try {
      await tauri.core.invoke("library_copy", { text });
      const prev = btn.innerHTML;
      btn.classList.add("done");
      btn.innerHTML = ICON.check + (btn.querySelector("span") ? "<span>Copied</span>" : "");
      toast(msg);
      setTimeout(() => { btn.classList.remove("done"); btn.innerHTML = prev; }, 1400);
    } catch (error) { toast(`Copy failed: ${error}`); }
  }

  async function retry(i, btn) {
    btn.disabled = true;
    try { await tauri.core.invoke("library_retry", { folder: i.files.folder }); }
    catch (error) {
      btn.disabled = false;
      toast(`Retry failed: ${error}`);
    }
  }

  async function reveal(path) {
    try { await tauri.core.invoke("library_reveal", { path }); }
    catch (error) { toast(`Reveal failed: ${error}`); }
  }

  let toastTimer;
  function toast(msg) {
    const t = $("#toast");
    t.textContent = msg; t.classList.add("is-on");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => t.classList.remove("is-on"), 1500);
  }

  // Filters, search, keyboard
  function setKind(next) {
    const leavingDictionary = kind === "dictionary" && next !== "dictionary";
    if (leavingDictionary) window.seeDictionary.deactivate();
    kind = next;
    document.querySelectorAll("[data-kind]").forEach((c) => {
      c.classList.toggle("is-on", c.dataset.kind === kind);
      c.setAttribute("aria-selected", String(c.dataset.kind === kind));
    });
    $("#search").placeholder = kind === "dictionary" ? "Search words" : "Search";
    if (dictionary()) { dictionary().activate(); return; }
    const rows = visible();
    if (currentId !== WORDS && !rows.some((r) => r.id === currentId)) currentId = rows[0]?.id;
    renderList(); renderDetail();
    if (leavingDictionary) return reload();
  }
  for (const button of document.querySelectorAll("[data-kind]")) {
    button.addEventListener("click", () => setKind(button.dataset.kind));
  }
  const openSettings = () => tauri.core.invoke("settings_open");
  $("#words-row").addEventListener("click", () => route(WORDS));
  $("#settings").addEventListener("click", openSettings);
  $("#search").addEventListener("input", (e) => { query = e.target.value; renderList(); });
  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f") { e.preventDefault(); $("#search").focus(); $("#search").select(); return; }
    if (e.metaKey && e.key === ",") { e.preventDefault(); openSettings(); return; }
    if (e.key === "Escape" && document.activeElement === $("#search")) { e.preventDefault(); $("#search").value = ""; query = ""; renderList(); return; }
    if (["INPUT", "TEXTAREA"].includes(e.target.tagName) || e.metaKey || e.ctrlKey || e.altKey) return;
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "j" && e.key !== "k") return;
    if (dictionary()) { e.preventDefault(); dictionary().move(e.key === "ArrowDown" || e.key === "j" ? 1 : -1); return; }
    const ids = visible().map((r) => r.id);
    const next = ids[ids.indexOf(currentId) + (e.key === "ArrowDown" || e.key === "j" ? 1 : -1)];
    if (next) { e.preventDefault(); select(next); $(`.row[data-id="${CSS.escape(next)}"]`)?.scrollIntoView({ block: "nearest" }); }
  });

  function reload() {
    if (dictionary()) return;
    pending = true;
    if (!loading) loading = Promise.resolve().then(async () => {
      try {
        while (pending) {
          pending = false;
          await refresh();
        }
      } finally { loading = null; }
    });
    return loading;
  }

  async function refresh() {
    const previousZone = zone;
    const calendarChanged = updateCalendar();
    try {
      const next = await tauri.core.invoke("library_items", { known: versions });
      const previous = items.find((i) => i.id === currentId);
      const byId = new Map(items.map((i) => [i.id, i]));
      const changed = !loaded || next.changed.length > 0 || Object.keys(next.versions).length !== items.length;
      for (const item of next.changed) byId.set(item.id, item);
      if (changed) {
        items = inOrder(Object.keys(next.versions).map((id) => byId.get(id)));
        for (const id of requestedDownloads) {
          if (versions[id] !== next.versions[id]) requestedDownloads.delete(id);
        }
      }
      versions = next.versions;
      if (loaded && !changed && !calendarChanged) return;
      loaded = true;
      if (!currentId || !known(currentId)) currentId = items[0]?.id ?? null;
      if (dictionary()) return;
      const scroll = $("#list").scrollTop;
      renderList();
      // A fix being typed survives a reload unless its line is gone.
      const fix = $(".fix");
      if (editing) {
        const lines = items.find((i) => i.id === editing.id)?.lines;
        if (lines?.[editing.idx]?.startMs !== editing.startMs)
          editing.idx = lines?.findIndex(l => l.startMs === editing.startMs && l.text === editing.original) ?? -1;
      }
      const kept = editing && editing.idx >= 0 && items.find((i) => i.id === editing.id)?.lines[editing.idx];
      if (editing && !kept) editing = null;
      const detail = $("#detail");
      const atBottom = detail.scrollHeight - detail.scrollTop - detail.clientHeight < 40;
      const stickToBottom = atBottom && items.find((i) => i.id === currentId)?.state === "recording";
      const current = items.find((i) => i.id === currentId);
      if (previous !== current || zone !== previousZone || !previous && currentId !== WORDS) {
        const caret = fix && kept && document.activeElement === fix ? [fix.selectionStart, fix.selectionEnd] : null;
        renderDetail();
        if (caret) $(".fix")?.setSelectionRange(...caret);
      }
      if (stickToBottom) detail.scrollTop = detail.scrollHeight;
      $("#list").scrollTop = scroll;
    } catch (error) { toast(`Library could not load: ${error}`); }
  }

  /* Routes the menu and the Dictionary open the Library on:
     "dictionary" or "dictionary:<term>", "edit:<item>@<startMs>" to fix a
     line, "<item>@<startMs>" to show one, or a bare item id. */
  async function route(path) {
    if (!path) return;
    if (path === WORDS) {
      if (kind === "dictionary") setKind("all");
      select(WORDS);
      return;
    }
    if (path === "dictionary" || path.startsWith("dictionary:")) {
      setKind("dictionary");
      if (path.startsWith("dictionary:")) window.seeDictionary.select(path.slice(11));
      return;
    }
    const edit = path.startsWith("edit:");
    const [id, at] = (edit ? path.slice(5) : path).split("@");
    if (kind === "dictionary" || (kind !== "all" && !id.startsWith(kind))) await setKind("all");
    if (!items.some((i) => i.id === id)) await reload();
    const i = items.find((x) => x.id === id);
    if (!i) return;
    currentId = id;
    const idx = at == null ? -1 : i.lines.findIndex((l) => l.startMs === +at);
    editing = null;
    target = idx >= 0 ? { id, startMs: i.lines[idx].startMs } : null;
    if (edit && idx >= 0 && fixable(i, i.lines[idx])) editing = { id, idx, original: i.lines[idx].text, startMs: i.lines[idx].startMs, draft: i.lines[idx].text, error: null };
    renderList();
    renderDetail();
    $(`.row[data-id="${CSS.escape(id)}"]`)?.scrollIntoView({ block: "nearest" });
  }

  window.seeLibrary = {
    $, esc, fmt, toast, ICON, GLYPH,
    query: () => query,
    current: () => dictionary() ? null : currentId,
    open: (id, startMs) => route(startMs == null ? id : `${id}@${startMs}`),
  };

  document.addEventListener("DOMContentLoaded", async () => {
    let start = null;
    try { start = decodeURIComponent(location.hash.slice(1)) || null; } catch { start = null; }
    if (params.get("kind")) setKind(params.get("kind"));
    // Listening first, so a Review click during a slow first load still lands.
    tauri.event.listen("library-changed", reload);
    tauri.event.listen("library-select", ({ payload }) => route(payload));
    window.addEventListener("focus", reload);
    setInterval(() => {
      if (!document.hidden && (renderedDay !== new Date().toDateString() ||
          zone !== new Intl.DateTimeFormat().resolvedOptions().timeZone)) reload();
    }, 60_000);
    // The Dictionary and Words load on their own, so they open without waiting
    // for every dictation, take and meeting to be read.
    const early = start === "dictionary" || !!start?.startsWith("dictionary:") || start === WORDS;
    if (early) await route(start);
    else { renderList(); renderDetail(); }
    await reload();
    if (!early) await route(start);
  });
})();
