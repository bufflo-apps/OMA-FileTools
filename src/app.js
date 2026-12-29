"use strict";
// OMA-FileTools frontend. No innerHTML with unescaped data: every dynamic
// string goes through esc() or textContent.
// withGlobalTauri is off: use the internals bridge directly.
const internals = window.__TAURI_INTERNALS__;
const invoke = internals?.invoke
  ? (cmd, args) => internals.invoke(cmd, args)
  : async () => { throw new Error("Tauri 환경이 아닙니다 (브라우저 미리보기)"); };
const listen = internals?.transformCallback
  ? async (event, fn) => {
      const handler = internals.transformCallback(fn);
      await invoke("plugin:event|listen", { event, target: { kind: "Any" }, handler });
      return () => {};
    }
  : async () => () => {};

const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) =>
  ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const fmtBytes = (n) => {
  n = Number(n) || 0;
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
};
const fmtDate = (sec) => sec ? new Date(sec * 1000).toLocaleString("ko-KR") : "-";
function setStatus(msg) { $("status").textContent = msg; }

// ---- modal / progress ----
let modalResolve = null;
function showModal(title, body, { progress = false, cancel = false, okText = "확인" } = {}) {
  $("modalTitle").textContent = title;
  $("modalBody").textContent = body || "";
  $("modalProgress").classList.toggle("hidden", !progress);
  $("modalCancel").classList.toggle("hidden", !cancel);
  $("modalOk").textContent = okText;
  $("barFill").style.width = "0%";
  $("progressText").textContent = "";
  $("modalBack").classList.remove("hidden");
  return new Promise((res) => { modalResolve = res; });
}
function closeModal(val) {
  $("modalBack").classList.add("hidden");
  if (modalResolve) { modalResolve(val); modalResolve = null; }
}
$("modalOk").addEventListener("click", () => closeModal(true));
$("modalCancel").addEventListener("click", async () => {
  try { await invoke("cancel_cmd"); } catch (e) { /* ignore */ }
  closeModal(false);
});
listen("progress", (e) => {
  const p = e.payload || {};
  const pct = p.total > 0 ? Math.round((p.done / p.total) * 100) : 0;
  $("barFill").style.width = pct + "%";
  $("progressText").textContent =
    `${p.phase || ""} ${p.done}/${p.total} (${pct}%) ${p.current || ""}`;
});
async function confirmBox(title, body) {
  return showModal(title, body, { okText: "실행", cancel: true });
}
async function infoBox(title, body) { return showModal(title, body); }
async function runWithProgress(title, fn) {
  const done = showModal(title, "", { progress: true, cancel: true, okText: "닫기" });
  try {
    const r = await fn();
    $("barFill").style.width = "100%";
    return r;
  } finally {
    closeModal(true);
    await done.catch(() => {});
  }
}

// ---- settings ----
let settings = {};
async function loadSettings() {
  try { settings = (await invoke("get_settings")) || {}; }
  catch (e) { settings = {}; setStatus("설정 불러오기 실패: " + e); }
  if (settings._load_error) {
    const msg = settings._load_error;
    delete settings._load_error;
    setTimeout(() => infoBox("설정 파일 문제", msg), 0);
  }
  if (settings.theme) {
    document.documentElement.dataset.theme = settings.theme;
    $("themeSel").value = settings.theme;
  }
  for (const [id, key] of [["cmpLeft","cmpLeft"],["cmpRight","cmpRight"],["cmpExcludes","cmpExcludes"],
      ["dupeMoveDest","dupeMoveDest"],["setUpdateUrl","updateUrl"]]) {
    if (settings[key]) $(id).value = settings[key];
  }
  if (Array.isArray(settings.dupeFolders)) { dupeFolders = settings.dupeFolders; renderDupeFolders(); }
}
let saveTimer = null;
function saveSettings() {
  settings.theme = $("themeSel").value;
  settings.cmpLeft = $("cmpLeft").value;
  settings.cmpRight = $("cmpRight").value;
  settings.cmpExcludes = $("cmpExcludes").value;
  settings.dupeMoveDest = $("dupeMoveDest").value;
  settings.updateUrl = $("setUpdateUrl").value;
  settings.dupeFolders = dupeFolders;
  clearTimeout(saveTimer);
  saveTimer = setTimeout(() =>
    invoke("save_settings", { settings })
      .catch((e) => setStatus("설정 저장 실패: " + e)), 300);
}
$("themeSel").addEventListener("change", () => {
  document.documentElement.dataset.theme = $("themeSel").value;
  saveSettings();
});

// ---- tabs ----
document.querySelectorAll("#mainTabs .tab").forEach((btn) => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("#mainTabs .tab").forEach((b) => b.classList.toggle("active", b === btn));
    document.querySelectorAll(".pane").forEach((p) =>
      p.classList.toggle("active", p.id === "pane-" + btn.dataset.tab));
    if (btn.dataset.tab === "history") refreshHistory();
  });
});
document.querySelectorAll(".subtab").forEach((btn) => {
  btn.addEventListener("click", () => {
    document.querySelectorAll(".subtab").forEach((b) => b.classList.toggle("active", b === btn));
    document.querySelectorAll(".subpane").forEach((p) =>
      p.classList.toggle("active", p.id === btn.dataset.sub));
  });
});
async function pickInto(inputId, directory) {
  try {
    const p = await invoke("pick_path", { directory, start: $(inputId).value || "" });
    if (p) { $(inputId).value = p; saveSettings(); }
  } catch (e) { setStatus("찾기 실패: " + e); }
}
$("pickCmpLeft").addEventListener("click", () => pickInto("cmpLeft", true));
$("pickCmpRight").addEventListener("click", () => pickInto("cmpRight", true));
$("pickDiffLeft").addEventListener("click", () => pickInto("diffLeft", false));
$("pickDiffRight").addEventListener("click", () => pickInto("diffRight", false));
document.querySelectorAll("[data-pick]").forEach((b) =>
  b.addEventListener("click", () => pickInto(b.dataset.pick, true)));
$("swapFolders").addEventListener("click", () => {
  const a = $("cmpLeft").value;
  $("cmpLeft").value = $("cmpRight").value;
  $("cmpRight").value = a;
  saveSettings();
});

// ================= 비교 =================
let cmpEntries = [];
const statusKo = { same: "같음", different: "다름", left_only: "왼쪽만", right_only: "오른쪽만", renamed: "이름변경", case_only: "대소문자만 다름" };
function cmpVisible(e) {
  if (e.status === "same") return $("fSame").checked;
  if (e.status === "different") return $("fDiff").checked;
  if (e.status === "left_only") return $("fLeft").checked;
  if (e.status === "right_only") return $("fRight").checked;
  return $("fRenamed").checked;
}
function renderCompare() {
  const rows = cmpEntries.filter(cmpVisible);
  const shown = rows.slice(0, 2000);
  let html = "<table><thead><tr><th></th><th>상태</th><th>경로</th><th>왼쪽 크기</th><th>오른쪽 크기</th><th>왼쪽 수정일</th><th>오른쪽 수정일</th><th>비고</th></tr></thead><tbody>";
  for (const e of shown) {
    html += `<tr class="st-${esc(e.status)}"><td><input type="checkbox" class="cmpSel" data-rel="${esc(e.rel)}" ${e.is_dir ? "disabled" : ""}></td>` +
      `<td>${esc(statusKo[e.status] || e.status)}</td><td>${e.is_dir ? "📁 " : ""}${esc(e.rel)}` +
      (e.renamed_to ? ` → ${esc(e.renamed_to)}` : "") + `</td>` +
      `<td>${e.left_size == null ? "-" : fmtBytes(e.left_size)}</td>` +
      `<td>${e.right_size == null ? "-" : fmtBytes(e.right_size)}</td>` +
      `<td>${fmtDate(e.left_mtime)}</td><td>${fmtDate(e.right_mtime)}</td>` +
      `<td>${esc(e.note || "")}</td></tr>`;
  }
  html += "</tbody></table>";
  if (rows.length > shown.length)
    html += `<p class="hint">${rows.length}개 중 ${shown.length}개만 표시합니다. 필터로 줄여 보세요.</p>`;
  $("cmpResult").innerHTML = html;
}
["fSame","fDiff","fLeft","fRight","fRenamed"].forEach((id) =>
  $(id).addEventListener("change", renderCompare));

$("compareBtn").addEventListener("click", async () => {
  saveSettings();
  setStatus("비교 중…");
  try {
    const r = await runWithProgress("폴더 비교", () => invoke("compare_cmd", {
      left: $("cmpLeft").value, right: $("cmpRight").value,
      criterion: $("cmpCriterion").value, excludes: $("cmpExcludes").value,
    }));
    cmpEntries = r.entries || [];
    const s = r.summary || {};
    $("cmpSummary").textContent =
      `같음 ${s.same} · 다름 ${s.different} · 왼쪽만 ${s.left_only} · 오른쪽만 ${s.right_only}` +
      ` · 이름변경 ${s.renamed || 0} · 대소문자 ${s.case_only || 0} · 파일 ${s.files} · 폴더 ${s.dirs}` +
      ((s.errors && s.errors.length)
        ? ` · 오류 ${s.errors.length}건: ${s.errors.slice(0, 20).join(" / ")}` +
          (s.errors.length > 20 ? ` … 외 ${s.errors.length - 20}건 (오류 로그 내보내기 참고)` : "")
        : "");
    renderCompare();
    setStatus("비교 완료");
  } catch (e) { setStatus("비교 실패: " + e); await infoBox("비교 실패", String(e)); }
});
$("compareCancel").addEventListener("click", () => invoke("cancel_cmd").catch(() => {}));

async function doSync(direction) {
  const selected = $("syncSelectedOnly").checked
    ? [...document.querySelectorAll(".cmpSel:checked")].map((c) => c.dataset.rel)
    : null;
  if (selected && selected.length === 0) { await infoBox("선택 없음", "동기화할 항목을 먼저 선택하세요."); return; }
  const args = {
    left: $("cmpLeft").value, right: $("cmpRight").value, direction,
    criterion: $("cmpCriterion").value, excludes: $("cmpExcludes").value,
    selected, mirrorDelete: $("syncMirror").checked,
  };
  try {
    const plan = await invoke("plan_sync_cmd", args);
    const body =
      `복사 ${plan.copy.length}개 (${fmtBytes(plan.bytes)})\n` +
      plan.copy.slice(0, 50).join("\n") +
      (plan.copy.length > 50 ? `\n… 외 ${plan.copy.length - 50}개` : "") +
      ((plan.delete && plan.delete.length)
        ? `\n\n휴지통으로 보낼 목적지 전용 파일 ${plan.delete.length}개\n` + plan.delete.slice(0, 50).join("\n")
        : "") +
      ((plan.warnings && plan.warnings.length)
        ? `\n\n제외된 항목 ${plan.warnings.length}건:\n` + plan.warnings.slice(0, 20).join("\n")
        : "") +
      "\n\n미리보기 이후 파일이 바뀌면 실행을 중단하고 다시 미리보기를 요구합니다. 덮어쓰는 옛 버전은 휴지통으로 보내 작업 이력에서 되돌릴 수 있습니다.";
    if (!(await confirmBox("동기화 미리보기", body || "복사할 파일이 없습니다."))) return;
    // 승인한 계획 그대로만 실행한다 (재계획하지 않음).
    const r = await runWithProgress("동기화", () => invoke("run_sync_cmd", { ...args, plan }));
    if (r.needs_repreview) {
      await infoBox("동기화 중단 — 다시 미리보기 필요",
        (r.errors || []).join("\n") || "미리보기 이후 파일이 바뀌었습니다.");
      $("compareBtn").click();
      return;
    }
    await infoBox("동기화 완료",
      `복사 ${r.copied}개 (${fmtBytes(r.bytes)}), 옛 버전 백업 ${r.backed_up || 0}개, 휴지통 ${r.deleted || 0}개` +
      ((r.warnings && r.warnings.length) ? `\n경고 ${r.warnings.length}건:\n` + r.warnings.slice(0, 20).join("\n") : "") +
      ((r.errors && r.errors.length) ? `\n실패 ${r.errors.length}건:\n` + r.errors.slice(0, 20).join("\n") : ""));
    $("compareBtn").click();
  } catch (e) { await infoBox("동기화 실패", String(e)); }
}
$("syncLR").addEventListener("click", () => doSync("left_to_right"));
$("syncRL").addEventListener("click", () => doSync("right_to_left"));
$("cmpReportBtn").addEventListener("click", async () => {
  try {
    const p = await invoke("save_text_file_cmd", {
      suggested: `compare-report.${$("cmpReportFmt").value}`,
      content: await invoke("compare_report_cmd", { format: $("cmpReportFmt").value }),
    });
    if (p) setStatus("보고서 저장: " + p);
  } catch (e) { await infoBox("보고서 실패", String(e)); }
});

// ---- 텍스트/hex/이미지/압축 비교 ----
function wordHtml(words, fallback) {
  if (!words || !words.length) return esc(fallback);
  return words.map(([w, diff]) =>
    diff ? `<span class="wordDiff">${esc(w)}</span>` : esc(w)).join("");
}
$("diffBtn").addEventListener("click", async () => {
  try {
    const r = await invoke("diff_cmd", {
      left: $("diffLeft").value, right: $("diffRight").value,
      ignoreWhitespace: $("diffIgnoreWs").checked,
    });
    $("diffSummary").textContent =
      `같음 ${r.same} · 바뀜 ${r.changed} · 왼쪽만 ${r.left_only} · 오른쪽만 ${r.right_only}` +
      (r.truncated ? " · 5000줄에서 잘림" : "");
    let html = "<table><thead><tr><th>왼쪽</th><th>내용</th><th>오른쪽</th><th>내용</th></tr></thead><tbody>";
    for (const l of r.lines.slice(0, 3000)) {
      const cls = l.kind === "same" ? "diffSame" : l.kind === "left" ? "diffLeft" : l.kind === "right" ? "diffRight" : "diffChanged";
      html += `<tr class="${cls}"><td>${l.left_no ?? ""}</td><td>${wordHtml(l.left_words, l.left_text)}</td>` +
        `<td>${l.right_no ?? ""}</td><td>${wordHtml(l.right_words, l.right_text)}</td></tr>`;
    }
    $("diffResult").innerHTML = html + "</tbody></table>";
  } catch (e) { await infoBox("텍스트 비교 실패", String(e)); }
});
$("hexBtn").addEventListener("click", async () => {
  try {
    const r = await invoke("hex_cmd", { left: $("diffLeft").value, right: $("diffRight").value });
    $("diffSummary").textContent = `같은 바이트 ${r.same_bytes} · 다른 바이트 ${r.diff_bytes}` + (r.truncated ? " · 일부만 표시" : "");
    let html = "<table><thead><tr><th>오프셋</th><th>왼쪽</th><th>오른쪽</th></tr></thead><tbody>";
    for (const row of r.rows) {
      html += `<tr class="${row.same ? "diffSame" : "diffChanged"}"><td>${row.offset}</td><td><code>${esc(row.left)}</code></td><td><code>${esc(row.right)}</code></td></tr>`;
    }
    $("diffResult").innerHTML = html + "</tbody></table>";
  } catch (e) { await infoBox("hex 비교 실패", String(e)); }
});
$("imageBtn").addEventListener("click", async () => {
  try {
    const r = await invoke("image_cmd", { left: $("diffLeft").value, right: $("diffRight").value });
    $("diffSummary").textContent =
      `왼쪽 ${r.left_w}×${r.left_h} · 오른쪽 ${r.right_w}×${r.right_h} · 해시 ${r.same_hash ? "같음" : "다름"}` +
      (r.pixel_diff_ratio != null ? ` · 픽셀 차이 ${(r.pixel_diff_ratio * 100).toFixed(2)}%` : "") +
      (r.note ? ` · ${r.note}` : "");
    $("diffResult").innerHTML = "";
  } catch (e) { await infoBox("이미지 비교 실패", String(e)); }
});
$("archiveBtn").addEventListener("click", async () => {
  try {
    const r = await invoke("archive_cmd", { left: $("diffLeft").value, right: $("diffRight").value });
    $("diffSummary").textContent = r.note || `내부 항목 ${r.entries.length}개`;
    let html = "<table><thead><tr><th>상태</th><th>내부 경로</th><th>왼쪽 크기</th><th>오른쪽 크기</th></tr></thead><tbody>";
    for (const e of r.entries) {
      html += `<tr class="st-${esc(e.status)}"><td>${esc(statusKo[e.status] || e.status)}</td><td>${esc(e.name)}</td>` +
        `<td>${e.left_size == null ? "-" : fmtBytes(e.left_size)}</td><td>${e.right_size == null ? "-" : fmtBytes(e.right_size)}</td></tr>`;
    }
    $("diffResult").innerHTML = html + "</tbody></table>";
  } catch (e) { await infoBox("압축 내부 비교 실패", String(e)); }
});

// ---- 3-way ----
$("threeBtn").addEventListener("click", async () => {
  try {
    const r = await runWithProgress("3-way 비교", () => invoke("three_cmd", {
      base: $("threeBase").value, left: $("threeLeft").value, right: $("threeRight").value,
      criterion: $("cmpCriterion").value, excludes: $("cmpExcludes").value,
    }));
    $("threeSummary").textContent = Object.entries(r.summary || {})
      .map(([k, v]) => `${k} ${v}`).join(" · ");
    let html = "<table><thead><tr><th>상태</th><th>경로</th></tr></thead><tbody>";
    for (const e of (r.entries || []).slice(0, 2000)) {
      html += `<tr><td>${esc(e.status)}</td><td>${esc(e.rel)}</td></tr>`;
    }
    $("threeResult").innerHTML = html + "</tbody></table>";
  } catch (e) { await infoBox("3-way 비교 실패", String(e)); }
});
$("mergeBtn").addEventListener("click", async () => {
  try {
    const r = await invoke("merge_cmd", {
      base: $("mergeBase").value, left: $("mergeLeft").value, right: $("mergeRight").value,
    });
    $("mergeResult").value = r.text;
    $("mergeSummary").textContent = r.conflicts
      ? `충돌 ${r.conflicts}곳 — 마커(<<<<<<<)를 직접 해결한 뒤 저장하세요.`
      : "충돌 없이 병합됐습니다.";
  } catch (e) { await infoBox("병합 실패", String(e)); }
});
$("mergeSaveBtn").addEventListener("click", async () => {
  if (!$("mergeLeft").value) { await infoBox("저장 실패", "왼쪽 파일 경로가 없습니다."); return; }
  if (!(await confirmBox("병합 결과 저장", `${$("mergeLeft").value} 파일을 병합 결과로 덮어씁니다.`))) return;
  try {
    await invoke("write_text_file_cmd", { path: $("mergeLeft").value, content: $("mergeResult").value });
    setStatus("병합 결과 저장 완료");
  } catch (e) { await infoBox("저장 실패", String(e)); }
});

// ================= 중복 =================
let dupeFolders = [];
let dupeGroups = [];
let dupeSelected = new Set();
function renderDupeFolders() {
  $("dupeFolderList").innerHTML = dupeFolders.map((f, i) =>
    `<li><span>${esc(f)}</span><button data-del-folder="${i}">삭제</button></li>`).join("");
  document.querySelectorAll("[data-del-folder]").forEach((b) =>
    b.addEventListener("click", () => {
      dupeFolders.splice(Number(b.dataset.delFolder), 1);
      renderDupeFolders(); saveSettings();
    }));
}
function addDupeFolder(p) {
  p = (p || "").trim();
  if (p && !dupeFolders.includes(p)) { dupeFolders.push(p); renderDupeFolders(); saveSettings(); }
}
$("dupeAddFolder").addEventListener("click", () => { addDupeFolder($("dupeFolderInput").value); $("dupeFolderInput").value = ""; });
$("dupePickFolder").addEventListener("click", async () => {
  const p = await invoke("pick_path", { directory: true, start: "" }).catch(() => null);
  if (p) addDupeFolder(p);
});
$("dupeSimilarity").addEventListener("input", () => { $("dupeSimVal").textContent = $("dupeSimilarity").value; });

// 날짜 입력(로컬 날짜)을 epoch 초로. 이전 날짜는 그날 끝까지 포함한다.
function dateToEpoch(value, endOfDay) {
  if (!value) return 0;
  const d = new Date(value + "T00:00:00");
  if (Number.isNaN(d.getTime())) return 0;
  return Math.floor(d.getTime() / 1000) + (endOfDay ? 86399 : 0);
}
function dupeOptions() {
  const list = (id) => $(id).value.split(",").map((s) => s.trim()).filter(Boolean);
  return {
    include_subfolders: $("dupeIncludeSub").checked,
    extensions: list("dupeExts").map((e) => e.replace(/^\./, "").toLowerCase()),
    min_size: (Number($("dupeMinKb").value) || 0) * 1024,
    max_size: (Number($("dupeMaxKb").value) || 0) * 1024,
    modified_after: dateToEpoch($("dupeAfter").value, false),
    modified_before: dateToEpoch($("dupeBefore").value, true),
    include_hidden: $("dupeHidden").checked,
    exclude_patterns: list("dupeExcludes"),
    protected_folders: list("dupeProtected"),
    include_empty: $("dupeEmpty").checked,
    similarity: Number($("dupeSimilarity").value) || 90,
    keep_folder_priority: list("dupeKeepFolders"),
    keep_regex: $("dupeKeepRegex").value,
  };
}
function updateDupeSelInfo() {
  let bytes = 0;
  for (const g of dupeGroups) for (const f of g.files)
    if (dupeSelected.has(f.path)) bytes += f.size;
  $("dupeSelInfo").textContent = `선택 ${dupeSelected.size}개 · ${fmtBytes(bytes)} 확보 가능`;
}
function renderDupeGroups() {
  let html = "";
  for (const g of dupeGroups.slice(0, 500)) {
    html += `<div class="group"><div class="groupHead"><span>그룹 ${g.id + 1}</span>` +
      `<span>${g.files.length}개</span><span>낭비 ${fmtBytes(g.wasted)}</span>` +
      (g.similarity != null ? `<span>유사도 ${g.similarity.toFixed(0)}%</span>` : "") +
      `<span>${esc(String(g.key).slice(0, 24))}</span></div>`;
    for (const f of g.files) {
      const isImage = /\.(png|jpe?g|gif|bmp|webp)$/i.test(f.name);
      html += `<div class="fileRow ${f.protected ? "protected" : ""}">` +
        `<input type="checkbox" class="dupeSel" data-path="${esc(f.path)}" ${dupeSelected.has(f.path) ? "checked" : ""} ${f.protected ? "disabled" : ""}>` +
        (isImage ? `<img class="thumb" data-thumb="${esc(f.path)}" alt="">` : "") +
        `<span class="path">${esc(f.path)}${f.protected ? " (보호)" : ""}</span>` +
        `<span class="meta">${fmtBytes(f.size)} · ${fmtDate(f.modified)}` +
        (f.width ? ` · ${f.width}×${f.height}` : "") + `</span></div>`;
    }
    html += "</div>";
  }
  if (dupeGroups.length > 500) html += `<p class="hint">그룹 ${dupeGroups.length}개 중 500개만 표시합니다.</p>`;
  $("dupeGroupList").innerHTML = html || '<p class="hint">중복이 없습니다.</p>';
  document.querySelectorAll(".dupeSel").forEach((c) =>
    c.addEventListener("change", () => {
      if (c.checked) dupeSelected.add(c.dataset.path); else dupeSelected.delete(c.dataset.path);
      updateDupeSelInfo();
    }));
  // Thumbnails load lazily, only for rows on screen.
  const io = new IntersectionObserver((ents) => {
    for (const en of ents) {
      if (!en.isIntersecting) continue;
      io.unobserve(en.target);
      invoke("dupe_thumb_cmd", { path: en.target.dataset.thumb, maxPx: 96 })
        .then((url) => { en.target.src = url; })
        .catch(() => { en.target.remove(); });
    }
  });
  document.querySelectorAll("img[data-thumb]").forEach((img) => io.observe(img));
  updateDupeSelInfo();
}
$("dupeScanBtn").addEventListener("click", async () => {
  if (!dupeFolders.length) { await infoBox("폴더 없음", "검사 폴더를 먼저 추가하세요."); return; }
  if ($("dupeAfter").value && $("dupeBefore").value &&
      $("dupeAfter").value > $("dupeBefore").value) {
    await infoBox("날짜 필터 오류", "수정일 이후 날짜가 이전 날짜보다 늦습니다.");
    return;
  }
  saveSettings();
  try {
    const r = await runWithProgress("중복 찾기", () => invoke("dupe_scan_cmd", {
      folders: dupeFolders, mode: $("dupeMode").value, options: dupeOptions(),
    }));
    dupeGroups = r.groups || [];
    dupeSelected = new Set();
    $("dupeSummary").textContent =
      `검사 ${r.scanned_files}개 (${fmtBytes(r.scanned_bytes)}) · 중복 그룹 ${dupeGroups.length}개` +
      ` · 여분 ${r.duplicate_files}개 · 확보 가능 ${fmtBytes(r.wasted_bytes)}` +
      ((r.empty_files && r.empty_files.length) ? ` · 빈 파일 ${r.empty_files.length}개` : "") +
      ((r.empty_folders && r.empty_folders.length) ? ` · 빈 폴더 ${r.empty_folders.length}개` : "") +
      (r.cancelled ? " · 취소됨" : "") +
      ((r.errors && r.errors.length)
        ? ` · 오류 ${r.errors.length}건: ${r.errors.slice(0, 20).join(" / ")}` +
          (r.errors.length > 20 ? ` … 외 ${r.errors.length - 20}건 (오류 로그 내보내기 참고)` : "")
        : "");
    renderEmptyLists(r.empty_files || [], r.empty_folders || []);
    renderDupeGroups();
    setStatus("중복 찾기 완료");
  } catch (e) { await infoBox("중복 찾기 실패", String(e)); }
});
function renderEmptyLists(emptyFiles, emptyFolders) {
  const section = (title, items) => items.length
    ? `<div class="group"><div class="groupHead"><span>${title} ${items.length}개</span></div>` +
      items.slice(0, 500).map((p) =>
        `<div class="fileRow"><span class="path">${esc(p)}</span></div>`).join("") +
      (items.length > 500 ? `<p class="hint">${items.length}개 중 500개만 표시합니다.</p>` : "") +
      "</div>"
    : "";
  $("dupeEmptyList").innerHTML =
    section("빈 파일", emptyFiles) + section("빈 폴더", emptyFolders);
}
$("dupeCancelBtn").addEventListener("click", () => invoke("cancel_cmd").catch(() => {}));
$("dupeAutoBtn").addEventListener("click", async () => {
  try {
    const paths = await invoke("dupe_auto_select_cmd", {
      rule: $("dupeKeepRule").value, options: dupeOptions(),
    });
    dupeSelected = new Set(paths);
    renderDupeGroups();
  } catch (e) { await infoBox("자동 선택 실패", String(e)); }
});
$("dupeClearSelBtn").addEventListener("click", () => { dupeSelected.clear(); renderDupeGroups(); });

async function dupeOp(title, cmd, extra) {
  const paths = [...dupeSelected];
  if (!paths.length) { await infoBox("선택 없음", "처리할 파일을 먼저 선택하세요."); return; }
  const body = `${paths.length}개 파일을 처리합니다.\n` + paths.slice(0, 50).join("\n") +
    (paths.length > 50 ? `\n… 외 ${paths.length - 50}개` : "");
  if (!(await confirmBox(title + " 미리보기", body))) return;
  try {
    const r = await runWithProgress(title, () => invoke(cmd, { paths, ...extra }));
    // Remove exactly the files the backend reports as done.
    const done = new Set(r.done_paths || []);
    for (const g of dupeGroups) g.files = g.files.filter((f) => !done.has(f.path));
    dupeGroups = dupeGroups.filter((g) => g.files.length > 1);
    dupeSelected = new Set([...dupeSelected].filter((p) => !done.has(p)));
    renderDupeGroups();
    await infoBox(title + " 완료",
      `성공 ${r.done}개 · 확보 ${fmtBytes(r.freed_bytes)}` +
      ((r.failed && r.failed.length) ? `\n실패 ${r.failed.length}건:\n` + r.failed.slice(0, 20).join("\n") : "") +
      (r.cancelled ? "\n취소됨" : ""));
  } catch (e) { await infoBox(title + " 실패", String(e)); }
}
$("dupeTrashBtn").addEventListener("click", () => dupeOp("휴지통으로 보내기", "dupe_trash_cmd", {}));
$("dupeMoveBtn").addEventListener("click", () => {
  if (!$("dupeMoveDest").value.trim()) { infoBox("이동 실패", "이동할 폴더를 입력하세요."); return; }
  saveSettings();
  dupeOp("폴더로 이동", "dupe_move_cmd", { destDir: $("dupeMoveDest").value });
});
$("dupeHardlinkBtn").addEventListener("click", async () => {
  // Keep the first unselected file of each group, hardlink the selected copies to it.
  const jobs = [];
  for (const g of dupeGroups) {
    const keep = g.files.find((f) => !dupeSelected.has(f.path));
    const dupes = g.files.filter((f) => dupeSelected.has(f.path)).map((f) => f.path);
    if (keep && dupes.length) jobs.push({ keep: keep.path, dupes });
  }
  if (!jobs.length) { await infoBox("선택 없음", "그룹마다 남길 파일 1개는 선택하지 않은 상태로, 교체할 복사본을 선택하세요."); return; }
  const total = jobs.reduce((n, j) => n + j.dupes.length, 0);
  if (!(await confirmBox("하드링크로 교체 미리보기",
    `${total}개 복사본을 남길 파일의 하드링크로 교체합니다. 내용은 그대로이고 공간만 절약됩니다.`))) return;
  try {
    const r = await runWithProgress("하드링크 교체", () => invoke("dupe_hardlink_cmd", { jobs }));
    await infoBox("하드링크 교체 완료",
      `성공 ${r.done}개 · 확보 ${fmtBytes(r.freed_bytes)}` +
      ((r.failed && r.failed.length) ? `\n실패 ${r.failed.length}건:\n` + r.failed.slice(0, 20).join("\n") : ""));
  } catch (e) { await infoBox("하드링크 교체 실패", String(e)); }
});
$("dupeReportBtn").addEventListener("click", async () => {
  try {
    const p = await invoke("save_text_file_cmd", {
      suggested: `dupe-report.${$("dupeReportFmt").value}`,
      content: await invoke("dupe_report_cmd", { format: $("dupeReportFmt").value }),
    });
    if (p) setStatus("보고서 저장: " + p);
  } catch (e) { await infoBox("보고서 실패", String(e)); }
});

// ================= 이름변경 =================
let rnEntries = [];
let rnRows = [];
let rnChecked = new Set();
let rnSteps = [];
function renderSteps() {
  $("rnSteps").innerHTML = rnSteps.map((s, i) =>
    `<div class="stepRow"><input type="checkbox" data-step-on="${i}" ${s.enabled ? "checked" : ""}>` +
    `<select data-step-kind="${i}">
       <option value="find_replace" ${s.kind === "replace" ? "selected" : ""}>찾기·바꾸기</option>
       <option value="prefix" ${s.kind === "prefix" ? "selected" : ""}>앞/뒤 붙이기</option>
       <option value="case" ${s.kind === "case" ? "selected" : ""}>대소문자</option>
     </select>` +
    `<input type="text" data-step-find="${i}" placeholder="찾기/앞" value="${esc(s.find || s.prefix || "")}">` +
    `<input type="text" data-step-replace="${i}" placeholder="바꾸기/뒤" value="${esc(s.replace || s.suffix || "")}">` +
    `<label><input type="checkbox" data-step-regex="${i}" ${s.regex ? "checked" : ""}> 정규식</label>` +
    `<button data-step-up="${i}">↑</button><button data-step-del="${i}">삭제</button></div>`).join("");
  const sync = () => {
    document.querySelectorAll("[data-step-on]").forEach((el) => { rnSteps[+el.dataset.stepOn].enabled = el.checked; });
    document.querySelectorAll("[data-step-kind]").forEach((el) => { rnSteps[+el.dataset.stepKind].kind = el.value; });
    document.querySelectorAll("[data-step-find]").forEach((el) => {
      const s = rnSteps[+el.dataset.stepFind];
      if (s.kind === "prefix") s.prefix = el.value;
      else if (s.kind === "case") s.case_mode = el.value;
      else s.find = el.value;
    });
    document.querySelectorAll("[data-step-replace]").forEach((el) => {
      const s = rnSteps[+el.dataset.stepReplace];
      if (s.kind === "prefix") s.suffix = el.value;
      else s.replace = el.value;
    });
    document.querySelectorAll("[data-step-regex]").forEach((el) => { rnSteps[+el.dataset.stepRegex].regex = el.checked; });
  };
  document.querySelectorAll("#rnSteps input, #rnSteps select").forEach((el) =>
    el.addEventListener("change", () => { sync(); refreshPreview(); }));
  document.querySelectorAll("[data-step-del]").forEach((b) =>
    b.addEventListener("click", () => { sync(); rnSteps.splice(+b.dataset.stepDel, 1); renderSteps(); refreshPreview(); }));
  document.querySelectorAll("[data-step-up]").forEach((b) =>
    b.addEventListener("click", () => {
      sync();
      const i = +b.dataset.stepUp;
      if (i > 0) { [rnSteps[i - 1], rnSteps[i]] = [rnSteps[i], rnSteps[i - 1]]; renderSteps(); refreshPreview(); }
    }));
}
$("rnAddStep").addEventListener("click", () => {
  rnSteps.push({ kind: "find_replace", enabled: true, find: "", replace: "", regex: false, prefix: "", suffix: "", case_mode: "none" });
  renderSteps();
});
function rnRules() {
  return {
    prefix: $("rPrefix").value, suffix: $("rSuffix").value,
    find: $("rFind").value, replace: $("rReplace").value,
    numbering: $("rNumbering").checked,
    number_digits: Number($("rDigits").value) || 3,
    number_start: Number($("rStart").value) || 1,
    number_step: Number($("rStep").value) || 1,
    number_position: $("rNumberPos").value,
    number_separator: $("rNumberSep").value,
    date: $("rDate").checked, date_format: $("rDateFormat").value,
    date_position: $("rDatePos").value, date_separator: $("rDateSep").value,
    case_mode: $("rCase").value, extension: $("rExtension").value,
    regex_find: $("rRegex").checked, template: $("rTemplate").value,
    cleanup_spaces: $("rCleanupSpaces").checked,
    cleanup_special: $("rCleanupSpecial").checked,
    trim_name: $("rTrim").checked, unicode_nfc: $("rNfc").checked,
    number_per_folder: $("rNumberPerFolder").checked,
    number_per_ext: $("rNumberPerExt").checked,
    number_style: $("rNumberStyle").value,
    steps: rnSteps,
  };
}
function applyRulesToUi(r) {
  const set = (id, v) => { if (v != null) $(id).value = v; };
  const chk = (id, v) => { $(id).checked = !!v; };
  set("rPrefix", r.prefix); set("rSuffix", r.suffix); set("rFind", r.find); set("rReplace", r.replace);
  chk("rNumbering", r.numbering); set("rDigits", r.number_digits); set("rStart", r.number_start);
  set("rStep", r.number_step); set("rNumberPos", r.number_position); set("rNumberSep", r.number_separator);
  chk("rDate", r.date); set("rDateFormat", r.date_format); set("rDatePos", r.date_position);
  set("rDateSep", r.date_separator); set("rCase", r.case_mode); set("rExtension", r.extension);
  chk("rRegex", r.regex_find); set("rTemplate", r.template || "");
  chk("rCleanupSpaces", r.cleanup_spaces); chk("rCleanupSpecial", r.cleanup_special);
  chk("rTrim", r.trim_name); chk("rNfc", r.unicode_nfc);
  chk("rNumberPerFolder", r.number_per_folder); chk("rNumberPerExt", r.number_per_ext);
  set("rNumberStyle", r.number_style || "decimal");
  rnSteps = Array.isArray(r.steps) ? r.steps : [];
  renderSteps();
}
// Virtual scroll: only the visible window of rows is in the DOM.
const ROW_H = 28;
function renderRnRows() {
  const box = $("rnRows");
  const scrollTop = box.scrollTop;
  const viewH = box.clientHeight || 500;
  const start = Math.max(0, Math.floor(scrollTop / ROW_H) - 5);
  const count = Math.ceil(viewH / ROW_H) + 10;
  const slice = rnRows.slice(start, start + count);
  let html = `<div style="height:${rnRows.length * ROW_H + 34}px;position:relative">` +
    `<table style="position:absolute;top:${start * ROW_H}px;left:0;right:0"><tbody>`;
  for (const r of slice) {
    html += `<tr class="${r.conflict || r.error ? "conflict" : r.changed ? "changedRow" : ""}" style="height:${ROW_H}px">` +
      `<td><input type="checkbox" class="rnSel" data-path="${esc(r.old_path)}" ${rnChecked.has(r.old_path) ? "checked" : ""}></td>` +
      `<td>${r.is_dir ? "📁 " : ""}${esc(r.old_name)}</td><td>→</td>` +
      `<td class="newName">${esc(r.new_name)}</td>` +
      `<td>${esc(r.error || (r.conflict ? "충돌" : r.changed ? "" : "변경 없음"))}</td>` +
      `<td class="hint">${esc(r.folder)}</td></tr>`;
  }
  html += "</tbody></table></div>";
  box.innerHTML = html || '<p class="hint">파일을 추가하세요.</p>';
  box.querySelectorAll(".rnSel").forEach((c) =>
    c.addEventListener("change", () => {
      if (c.checked) rnChecked.add(c.dataset.path); else rnChecked.delete(c.dataset.path);
    }));
  const changed = rnRows.filter((r) => r.changed && !r.conflict && !r.error).length;
  const conflicts = rnRows.filter((r) => r.conflict || r.error).length;
  $("rnSummary").textContent = `전체 ${rnRows.length}개 · 변경 ${changed}개 · 충돌/오류 ${conflicts}개 · 선택 ${rnChecked.size}개`;
}
$("rnRows").addEventListener("scroll", () => requestAnimationFrame(renderRnRows));
let previewTimer = null;
async function refreshPreview() {
  if (!rnEntries.length) { rnRows = []; renderRnRows(); return; }
  try {
    rnRows = await invoke("rename_preview_cmd", { entries: rnEntries, rules: rnRules() });
    renderRnRows();
  } catch (e) { setStatus("미리보기 실패: " + e); }
}
function queuePreview() {
  clearTimeout(previewTimer);
  previewTimer = setTimeout(refreshPreview, 150);
}
document.querySelectorAll("#pane-renamer input, #pane-renamer select").forEach((el) =>
  el.addEventListener("input", queuePreview));
async function rnAddPaths(paths) {
  if (!paths.length) return;
  try {
    const added = await runWithProgress("파일 수집", () => invoke("rename_collect_cmd", {
      paths, includeSubfolders: $("rnSubfolders").checked,
    }));
    const seen = new Set(rnEntries.map((e) => e.path));
    for (const e of added) if (!seen.has(e.path)) rnEntries.push(e);
    rnChecked = new Set(rnEntries.map((e) => e.path));
    await refreshPreview();
    setStatus(`이름변경 대상 ${rnEntries.length}개`);
  } catch (e) { await infoBox("추가 실패", String(e)); }
}
$("rnAddBtn").addEventListener("click", () => {
  const p = $("rnPathInput").value.trim();
  if (p) { rnAddPaths([p]); $("rnPathInput").value = ""; }
});
$("rnPickBtn").addEventListener("click", async () => {
  const p = await invoke("pick_path", { directory: true, start: "" }).catch(() => null);
  if (p) rnAddPaths([p]);
});
$("rnRemoveBtn").addEventListener("click", () => {
  rnEntries = rnEntries.filter((e) => !rnChecked.has(e.path));
  rnChecked.clear();
  refreshPreview();
});
$("rnClearBtn").addEventListener("click", () => {
  rnEntries = []; rnRows = []; rnChecked.clear(); renderRnRows();
});
$("rnCheckAll").addEventListener("change", () => {
  rnChecked = $("rnCheckAll").checked ? new Set(rnRows.map((r) => r.old_path)) : new Set();
  renderRnRows();
});
$("rnApplyBtn").addEventListener("click", async () => {
  const rows = rnRows.filter((r) => rnChecked.has(r.old_path));
  const todo = rows.filter((r) => r.changed && !r.conflict && !r.error);
  if (!todo.length) { await infoBox("변경 없음", "실행할 이름변경이 없습니다. 충돌 항목은 건너뜁니다."); return; }
  const body = `${todo.length}개 이름을 바꿉니다.\n` +
    todo.slice(0, 50).map((r) => `${r.old_name} → ${r.new_name}`).join("\n") +
    (todo.length > 50 ? `\n… 외 ${todo.length - 50}개` : "");
  if (!(await confirmBox("이름변경 미리보기", body))) return;
  try {
    const r = await runWithProgress("이름변경", () => invoke("rename_apply_cmd", { rows }));
    await infoBox("이름변경 완료",
      `성공 ${r.done}개 · 실패 ${r.failed}개` +
      ((r.errors && r.errors.length) ? "\n" + r.errors.slice(0, 20).join("\n") : ""));
    // Refresh entries from the renamed paths.
    const renamed = new Map((r.pairs || []).map(([o, n]) => [o, n]));
    rnEntries = rnEntries.map((e) => renamed.has(e.path) ? { ...e, path: renamed.get(e.path) } : e);
    const paths = rnEntries.map((e) => e.path);
    rnEntries = [];
    await rnAddPaths(paths);
  } catch (e) { await infoBox("이름변경 실패", String(e)); }
});
$("rnUndoBtn").addEventListener("click", async () => {
  try {
    const r = await runWithProgress("되돌리기", () => invoke("rename_undo_cmd"));
    await infoBox("되돌리기 완료", `성공 ${r.done}개 · 실패 ${r.failed}개` +
      ((r.errors && r.errors.length) ? "\n" + r.errors.slice(0, 20).join("\n") : ""));
  } catch (e) { await infoBox("되돌리기 실패", String(e)); }
});
async function refreshPresets() {
  try {
    const presets = await invoke("presets_cmd");
    $("rnPresetSel").innerHTML = presets.map((p) =>
      `<option value="${esc(p.name)}">${esc(p.name)}</option>`).join("");
    $("rnPresetSel").dataset.json = JSON.stringify(presets);
  } catch (e) { setStatus("프리셋 불러오기 실패: " + e); }
}
$("rnPresetSave").addEventListener("click", async () => {
  const name = $("rnPresetName").value.trim();
  if (!name) { await infoBox("프리셋", "프리셋 이름을 입력하세요."); return; }
  await invoke("preset_save_cmd", { preset: { name, rules: rnRules() } });
  $("rnPresetName").value = "";
  refreshPresets();
  setStatus("프리셋 저장: " + name);
});
$("rnPresetLoad").addEventListener("click", () => {
  const presets = JSON.parse($("rnPresetSel").dataset.json || "[]");
  const p = presets.find((x) => x.name === $("rnPresetSel").value);
  if (p) { applyRulesToUi(p.rules); refreshPreview(); }
});
$("rnPresetDelete").addEventListener("click", async () => {
  if (!$("rnPresetSel").value) return;
  await invoke("preset_delete_cmd", { name: $("rnPresetSel").value });
  refreshPresets();
});

// drag & drop onto the window: route by active tab
listen("tauri://drag-drop", (e) => {
  const paths = (e.payload && e.payload.paths) || [];
  if (!paths.length) return;
  const active = document.querySelector("#mainTabs .tab.active")?.dataset.tab;
  if (active === "dupe") paths.forEach(addDupeFolder);
  else if (active === "renamer") rnAddPaths(paths);
  else if (active === "compare") {
    if (!$("cmpLeft").value) $("cmpLeft").value = paths[0];
    else if (paths[1]) $("cmpRight").value = paths[1];
    else $("cmpRight").value = paths[0];
    saveSettings();
  }
});

// ================= 작업 이력 =================
const toolKo = { compare: "비교", dupe: "중복", renamer: "이름변경", system: "시스템" };
async function refreshHistory() {
  try {
    const items = await invoke("history_cmd", { limit: 500 });
    const filter = $("histFilter").value;
    const rows = items.filter((h) => !filter || h.tool === filter);
    $("histList").innerHTML = rows.map((h, i) =>
      `<div class="histRow ${h.ok ? "" : "fail"}">` +
      `<span class="when">${fmtDate(h.ts)}</span>` +
      `<span class="tool">${esc(toolKo[h.tool] || h.tool)}</span>` +
      `<span class="detail"><b>${esc(h.action)}</b> ${esc(h.detail)}</span>` +
      ((h.pairs && h.pairs.length && h.pairs.every((p) => String(p[1]).startsWith("/")))
        ? `<button data-undo="${i}">되돌리기 (${h.pairs.length}개)</button>` : "") +
      `</div>`).join("") || '<p class="hint">이력이 없습니다.</p>';
    document.querySelectorAll("[data-undo]").forEach((b) =>
      b.addEventListener("click", async () => {
        const h = rows[Number(b.dataset.undo)];
        if (!(await confirmBox("되돌리기", `${h.pairs.length}개 항목을 원래대로 되돌립니다.`))) return;
        try {
          const r = await runWithProgress("되돌리기", () =>
            invoke("history_undo_cmd", { pairs: h.pairs }));
          await infoBox("되돌리기 완료", `성공 ${r.done}개 · 실패 ${r.failed}개` +
            ((r.errors && r.errors.length) ? "\n" + r.errors.slice(0, 20).join("\n") : ""));
          refreshHistory();
        } catch (e) { await infoBox("되돌리기 실패", String(e)); }
      }));
  } catch (e) { setStatus("이력 조회 실패: " + e); }
}
$("histRefresh").addEventListener("click", refreshHistory);
$("histFilter").addEventListener("change", refreshHistory);

// ================= 설정 =================
$("updateCheckBtn").addEventListener("click", async () => {
  saveSettings();
  $("updateResult").textContent = "확인 중…";
  try {
    const r = await invoke("update_check_cmd", { url: $("setUpdateUrl").value.trim() });
    $("updateResult").textContent = r.message;
    if (r.update_available && r.url) {
      if (await confirmBox("새 버전 있음", `${r.message}\n다운로드 페이지를 열까요?`))
        await invoke("open_path", { path: r.url }).catch(() => {});
    }
  } catch (e) { $("updateResult").textContent = "확인 실패: " + e; }
});
$("settingsBackupBtn").addEventListener("click", async () => {
  try {
    const p = await invoke("settings_backup_cmd");
    if (p) setStatus("설정 백업 저장: " + p);
  } catch (e) { await infoBox("백업 실패", String(e)); }
});
$("settingsRestoreBtn").addEventListener("click", async () => {
  try {
    const ok = await invoke("settings_restore_cmd");
    if (ok) { await loadSettings(); await infoBox("복원 완료", "설정을 복원했습니다."); }
  } catch (e) { await infoBox("복원 실패", String(e)); }
});
$("errorLogBtn").addEventListener("click", async () => {
  try {
    const p = await invoke("error_log_export_cmd");
    if (p) setStatus("오류 로그 저장: " + p);
  } catch (e) { await infoBox("내보내기 실패", String(e)); }
});
["cmpLeft","cmpRight","cmpExcludes","dupeMoveDest","setUpdateUrl"].forEach((id) =>
  $(id).addEventListener("change", saveSettings));

// ---- init ----
(async () => {
  await loadSettings();
  renderSteps();
  renderRnRows();
  refreshPresets();
  try {
    const journal = await invoke("rename_journal_cmd");
    if (journal) $("rnJournal").textContent = "⚠ " + journal;
  } catch (e) { /* ignore */ }
  setStatus("준비됨");
})();
