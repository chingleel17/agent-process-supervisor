import { div, View } from "gpui-kit";
import { h_flex, v_flex, Input, InputState, TextView } from "gpui-base";
import { checking, closeOverlay, exec, focused, panes, props, run, spaces, theme, window as appWindow } from "herdr";
import { createHash } from "crypto";

const CLI = "agent-proc";
const MOD_NAME = "agent-proc-services";
const QUERY_TIMEOUT_MS = 10000;
// 包含 daemon 的 stop IPC 上限（30 秒）及 CLI 啟動／傳輸時間。
const OPERATION_TIMEOUT_MS = 40000;
const SPLIT_TIMEOUT_MS = 5000;
const LOG_LINES = 100;
const LOG_BYTES = 16384;
// CSI（顏色、游標）與 OSC（標題、超連結）跳脫序列；終端機才看得懂，面板只顯示文字。
const ANSI_ESCAPE = /\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g;
const HTML_ENTITIES = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
const EXEC_NOT_FOUND = /ENOENT|not found|no such file|os error 2\b|找不到指定的檔案/i;
const WINDOWS_PATH = /^(?:[A-Za-z]:[\\/]|[\\/]{2})/;
const DEFAULT_DOMAIN = "local";
const CACHE_TTL_MS = 60000;
const CACHE_LIMIT = 32;
// layout block 以 props.role = "status" 掛載為狀態欄指示器。
const STATUS_ROLE = "status";
// daemon 每 15 秒核對 managed 服務健康，清單不需 --refresh 即可反映狀態。
const STATUS_POLL_MS = 10000;
const START_MESSAGES = new Map([
  ["STARTED", "已啟動"],
  ["REUSED_EXISTING", "已在執行"],
  ["REUSED_UNHEALTHY", "既有服務不健康"],
  ["PORT_CONFLICT", "啟動衝突（PORT_CONFLICT）"],
]);

// Herdr 重開面板時會建立新 View；同一個 App 內仍可共用最近的清單。
const listCache = new Map();
const pendingSplits = new Map();
const pendingMutations = new Map();
let cacheVersion = 0;

function invalidateLists() {
  listCache.clear();
  cacheVersion++;
}

function activeProject(source) {
  const terminal = source
    ? panes().find((pane) => pane.tab === source.tab && pane.terminal === source.terminal)
    : focused();
  if (source && !terminal) return { spaceId: null, folder: null };
  const space = spaces().find((item) => source
    ? item.id === source.space && item.tabs?.some((tab) => tab.id === source.tab)
    : item.id === terminal?.space);
  const cwd = terminal?.cwd;
  const address = terminal?.terminal;
  const local = space?.machine === null && address && !address.includes("/");
  const folder = local && cwd && (cwd.startsWith("/") || WINDOWS_PATH.test(cwd)) ? cwd : null;
  return { spaceId: space?.id ?? null, folder, terminal: folder ? address : null };
}

function displayPath(path) {
  if (!WINDOWS_PATH.test(path)) return path;
  return path.replace(/\//g, "\\").replace(/^[a-z]:/, (drive) => drive.toUpperCase());
}

function pathKey(path) {
  const displayed = displayPath(path);
  return WINDOWS_PATH.test(path) ? displayed.toLowerCase() : displayed;
}

function expireMutations() {
  for (const [request, deadline] of pendingMutations) {
    if (Date.now() < deadline) continue;
    pendingMutations.delete(request);
    invalidateLists();
  }
}

export function parseCommand(text) {
  if (/[\r\n\u0000\u2028\u2029]/.test(text)) throw new Error("請輸入單行命令。");
  const argv = [];
  let quote = null;
  let token = null;
  for (const character of text) {
    if (quote) {
      if (character === quote) quote = null;
      else token += character;
    } else if (character === '"' || character === "'") {
      quote = character;
      token ??= "";
    } else if (/\s/.test(character)) {
      if (token !== null) argv.push(token);
      token = null;
    } else if ("|&;<>".includes(character)) {
      throw new Error("只接受單一命令，不支援管線、重新導向或串接。");
    } else {
      token = (token ?? "") + character;
    }
  }
  if (quote) throw new Error("命令中有未閉合的引號。");
  if (token !== null) argv.push(token);
  if (!argv[0]?.trim()) throw new Error("請輸入要啟動的程式名稱。");
  return argv;
}

export function commandName(cwd, argv) {
  const digest = createHash("sha256").update(JSON.stringify([pathKey(cwd), argv])).digest("hex");
  return `cmd-${digest.slice(0, 32)}`;
}

async function query(args, cwd) {
  let result;
  try {
    result = await exec(CLI, args, { cwd, timeout: QUERY_TIMEOUT_MS });
  } catch (error) {
    if (EXEC_NOT_FOUND.test(String(error))) {
      throw new Error(cwd
        ? "無法執行 agent-proc，請確認 CLI 在 PATH 中，且目前終端目錄仍存在。"
        : "找不到 agent-proc CLI，請確認已安裝且可從 PATH 執行。");
    }
    throw error;
  }
  if (result.code !== 0) {
    const output = (result.stderr.trim() || result.stdout.trim()).slice(0, 1000);
    throw new Error(output || `CLI 結束碼 ${result.code}`);
  }
  try {
    return JSON.parse(result.stdout);
  } catch {
    throw new Error("agent-proc 未回傳有效 JSON，請確認 CLI 版本相容。");
  }
}

export function cleanLog(text) {
  return text.replace(ANSI_ESCAPE, "").replace(/\r\n?/g, "\n").replace(/\n{3,}/g, "\n\n").trimEnd();
}

function escapeHtml(text) {
  return text.replace(/[&<>"']/g, (character) => HTML_ENTITIES[character]);
}

function selectableText(scopeId, field, text) {
  // TextView 將 textarea 解析成保留空白的普通段落；pre 會變成不換行的程式碼區塊。
  // HTML 會略過 textarea 開頭的第一個換行，補一個以保留日誌原有的空行。
  const padding = text.startsWith("\n") ? "\n" : "";
  return TextView.html(`service-detail-${field}-${scopeId}`, `<textarea>${padding}${escapeHtml(text)}</textarea>`)
    .selectable(true).w_full().min_w(0);
}

export function runningCount(scopes) {
  return scopes.filter((scope) => scope.process_status === "RUNNING").length;
}

function errorText(error) {
  return error instanceof Error ? error.message : String(error);
}

async function operation(args, cwd) {
  try {
    const reply = await exec(CLI, args, { cwd, timeout: OPERATION_TIMEOUT_MS });
    return { code: reply.code, value: JSON.parse(reply.stdout) };
  } catch {
    // 不轉載 exec 例外（內容可能含完整命令）；也不能假設請求未送達。
    return { value: null };
  }
}

function startOutcome({ code, value }) {
  const error = value?.error?.code;
  if (["SERVICE_CONFLICT", "PORT_CONFLICT"].includes(error)) return { message: `啟動衝突（${error}）` };
  if (["IDENTITY_UNVERIFIED", "SURFACE_UNREACHABLE", "DAEMON_UNAVAILABLE", "DAEMON_STOPPING"].includes(error)) {
    return { message: `啟動結果待確認（${error}）`, scope: value.error.existing };
  }
  if (typeof error === "string") return { message: `啟動失敗（${error}）` };
  if (code !== 0 || !isScope(value)) return { message: "啟動結果待確認，請重新整理。" };
  const message = START_MESSAGES.get(value.result);
  return message ? { message, scope: value } : { message: "啟動結果待確認，請重新整理。" };
}

function outcomeMessage({ message, scope }) {
  if (scope?.process_status === "STOPPED") return "本次服務已結束。";
  if (scope?.process_status === "FAILED") return "本次服務執行失敗。";
  return message;
}

function isScope(scope) {
  const key = scope?.service_key;
  return typeof scope?.scope_id === "string" && typeof key?.project === "string"
    && typeof key.domain === "string" && typeof key.service_name === "string";
}

function sameScope(value, scope) {
  return isScope(value) && value.scope_id === scope.scope_id
    && value.service_key.project === scope.service_key.project
    && value.service_key.domain === scope.service_key.domain
    && value.service_key.service_name === scope.service_key.service_name;
}

function stopOutcome({ code, value }, scope) {
  const matched = sameScope(value, scope) && value.dry_run === false;
  const error = matched || !value?.scope_id ? value?.error : null;
  if (matched && code === 0 && !error && value.process_status === "STOPPED" && value.cleanup?.complete === true) {
    return "已停止服務。";
  }
  if (["STOP_TIMEOUT", "DAEMON_UNAVAILABLE", "DAEMON_STOPPING", "SURFACE_UNREACHABLE"].includes(error?.code)) {
    return `停止結果待確認（${error.code}），請重新整理。`;
  }
  const reason = (matched && value.unstoppable_reason) || error?.message || error?.code;
  if (reason) {
    const denied = !(value?.cleanup?.attempts > 0) && [
      "INVALID_REQUEST", "POLICY_DENIED", "IDENTITY_UNVERIFIED", "BOUNDARY_DEGRADED",
      "UNAUTHORIZED", "SURFACE_UNAVAILABLE", "PERSISTENCE_UNVERIFIED",
    ].includes(error?.code);
    return `停止${denied ? "遭拒" : "失敗"}：${reason}`;
  }
  if (matched && value.cleanup?.complete === false) return "停止失敗：程序清理未完成。";
  return "停止結果待確認，請重新整理。";
}

function stopUnavailable({ detail }) {
  if (!detail.value) return "取得詳情後才能預覽停止。";
  const current = detail.value;
  if (current.ownership === "OBSERVED") return "外部服務（OBSERVED）不可停止。";
  if (current.process_status === "STOPPED") return "服務已結束。";
  if (current.stoppable !== true) return current.unstoppable_reason ?? "Daemon 尚未驗證可安全停止此服務。";
  return null;
}

function action(id, label, colors, handler, selected = false) {
  return div().id(id).px(11).py(6).rounded(5).border_1()
    .border_color(selected ? colors.accent : colors.border)
    .bg(selected ? colors.selected : colors.surface)
    .text_color(selected ? colors.foreground : colors.muted).text_size(12)
    .hover((style) => style.bg(colors.hover)).cursor_pointer().child(label)
    .on_click((_event, cx) => handler(cx));
}

function serviceGroups(scopes) {
  const projects = new Map();
  for (const scope of scopes) {
    const { project, domain } = scope.service_key;
    if (!projects.has(project)) projects.set(project, new Map());
    const domains = projects.get(project);
    if (!domains.has(domain)) domains.set(domain, []);
    domains.get(domain).push(scope);
  }
  return projects;
}

function statusColor(status, colors) {
  switch (status) {
    case "RUNNING": return colors.idle;
    case "STARTING": return colors.working;
    case "FAILED": return colors.blocked;
    default: return colors.muted;
  }
}

function statusLabel(status, colors) {
  return div().px(7).py(3).rounded(4).bg(colors.chrome)
    .font_semibold().text_size(10).text_color(statusColor(status, colors)).child(status);
}

function scopeMetadata(scope, colors) {
  return h_flex().flex_wrap().gap(8).text_size(11).text_color(colors.muted).children([
    div().child(`就緒 ${scope.readiness}`),
    div().child(`埠 ${scope.actual_port ?? "—"}`),
    div().child(scope.ownership),
  ]);
}

function serviceRow(scope, colors, onClick) {
  return v_flex().id(`scope-${scope.scope_id}`).gap(6).px(12).py(9).rounded(6)
    .border_l_2().border_color(statusColor(scope.process_status, colors))
    .bg(colors.raised).hover((style) => style.bg(colors.hover)).cursor_pointer()
    .on_click((_event, cx) => onClick(cx))
    .child(h_flex().items_center().justify_between().gap(8)
      .child(div().flex_1().min_w(0).truncate().font_semibold().text_size(14)
        .child(scope.service_key.service_name))
      .child(statusLabel(scope.process_status, colors)))
    .child(scopeMetadata(scope, colors));
}

function sectionTitle(label, colors) {
  return div().text_size(11).font_semibold().text_color(colors.muted).child(label);
}

function notice(title, body, colors, tone = colors.accent) {
  return v_flex().gap(7).p(16).rounded(6).border_l_2().border_color(tone).bg(colors.raised)
    .child(div().font_semibold().text_size(14).child(title))
    .child(div().text_size(12).text_color(colors.muted).child(body));
}

export default class ServiceView extends View {
  init(initialProps, cx) {
    const instance = props() ?? initialProps;
    if (instance?.role === STATUS_ROLE) {
      this.status = { count: null, error: null, busy: false, version: -1 };
      if (!checking()) cx.timer.every(STATUS_POLL_MS, (context) => this.pollStatus(context));
      return;
    }
    this.source = instance?.source ?? null;
    this.overlay = instance?.overlay ?? null;
    this.splitRequest = null;
    this.splitError = null;
    this.mode = "project";
    this.spaceId = null;
    this.folder = null;
    this.terminal = null;
    this.inputError = null;
    this.viewVersion = 0;
    this.cacheVersion = cacheVersion;
    this.busy = false;
    this.closed = false;
    this.outcome = null;
    if (!this.overlay) {
      this.input = InputState.new({ placeholder: "npm run dev" });
    }
    this.listVersion = 0;
    this.list = null;
    this.selection = null;
    if (this.overlay && !checking()) {
      // 命令面板只啟動分割流程；服務內容只在窗格內呈現。
      cx.timer.after(0, (context) => this.openSplit(context));
    }
    const request = instance?.splitRequest;
    if (this.source && pendingSplits.has(request)) {
      // Herdr 的 run 只送出命令；由成功掛載的同一份 mod 回報。
      cx.timer.after(0, () => {
        const pending = pendingSplits.get(request);
        if (!pending) return;
        pendingSplits.delete(request);
        closeOverlay(pending);
      });
    }
  }

  close() {
    this.closed = true;
    pendingSplits.delete(this.splitRequest);
    this.input?.release();
  }

  pollStatus(cx) {
    if (this.closed || this.status.busy || appWindow()?.visible === false) return;
    this.status.busy = true;
    const version = cacheVersion;
    cx.spawn(async (asyncContext) => {
      let next;
      try {
        const { scopes } = await query(["list", "--all", "--json"]);
        if (!Array.isArray(scopes)) throw new Error("agent-proc 的服務清單格式不相容。");
        next = { count: runningCount(scopes), error: null };
      } catch (error) {
        next = { count: null, error: errorText(error) };
      }
      this.status = { ...next, busy: false, version };
      if (!this.closed) asyncContext.notify();
    });
  }

  renderStatus(cx, colors) {
    // 首次繪製或面板操作使清單失效時立即重新計數。
    if (!checking() && this.status.version !== cacheVersion) this.pollStatus(cx);
    const { count, error } = this.status;
    const shown = count ?? "—";
    const dot = error ? colors.blocked : count ? colors.idle : colors.dim;
    const tip = error
      ? `agent-proc 狀態讀取失敗：${error.slice(0, 200)}`
      : `${shown} 項服務執行中。點擊開啟 agent-proc 服務面板。`;
    return h_flex().id("agent-proc-status").size_full().px(10).gap(6).items_center()
      .bg(colors.chrome).border_t(1).border_color(colors.border)
      .text_size(11.8).text_color(colors.muted).cursor_pointer()
      .hover((style) => style.text_color(colors.foreground)).tooltip(tip)
      .on_click(() => run("mod.open", { name: MOD_NAME }))
      .child(div().flex_none().size(7).rounded(4).bg(dot))
      .child(div().truncate().child(`${shown} proc`));
  }

  openSplit(cx) {
    if (this.splitRequest !== null) return;
    const terminal = focused();
    const candidates = panes().filter((item) => item.terminal === terminal?.terminal
      && item.tab === terminal?.tab);
    const pane = terminal?.pane
      ? candidates.find((item) => item.pane === terminal.pane)
      : candidates.length === 1 ? candidates[0] : null;
    const space = spaces().find((item) => item.id === terminal?.space);
    if (!pane || !terminal.terminal || space?.machine !== null || terminal.terminal.includes("/")) {
      this.splitError = "請先將焦點移到本機終端窗格，再開啟右側檢視。";
      cx.notify();
      return;
    }

    const id = `${this.overlay}:${Date.now()}:${Math.random()}`;
    this.splitRequest = id;
    this.splitError = null;
    pendingSplits.set(id, this.overlay);
    try {
      run("pane.split", {
        pane: pane.pane,
        direction: "right",
        mod: MOD_NAME,
        props: {
          source: { terminal: terminal.terminal, space: space.id, tab: pane.tab },
          splitRequest: id,
        },
      });
      cx.timer.after(SPLIT_TIMEOUT_MS, (context) => {
        if (!pendingSplits.delete(id)) return;
        this.splitRequest = null;
        this.splitError = "未能確認右側窗格已開啟。請確認來源終端仍在目前分頁。";
        context.notify();
      });
    } catch (error) {
      pendingSplits.delete(id);
      this.splitRequest = null;
      this.splitError = `無法開啟右側窗格：${errorText(error)}`;
    }
    cx.notify();
  }

  syncProject(cx) {
    const { spaceId, folder, terminal = null } = activeProject(this.source);
    if (this.spaceId === spaceId && this.folder === folder && this.terminal === terminal) return false;
    this.spaceId = spaceId;
    this.folder = folder;
    this.terminal = terminal;
    this.resetView();
    if (this.mode === "project") {
      this.loadList(cx);
      return true;
    }
    return false;
  }

  loadList(cx, refresh = false) {
    this.cacheVersion = cacheVersion;
    const version = ++this.listVersion;
    const generation = cacheVersion;
    const folder = this.folder;
    const all = this.mode === "all";
    this.list = null;
    if (checking() || (!all && !folder)) return;
    const cacheKey = all ? "all" : `project:${pathKey(folder)}`;
    const cached = listCache.get(cacheKey);
    if (!refresh && !pendingMutations.size && cached && Date.now() - cached.time < CACHE_TTL_MS) {
      this.list = cached.list;
      return;
    }
    const args = ["list", "--json"];
    if (all) args.push("--all");
    if (refresh) args.push("--refresh");
    const cwd = all ? undefined : folder;
    this.list = { loading: true };
    cx.spawn(async (asyncContext) => {
      let list;
      try {
        const { scopes, project } = await query(args, cwd);
        if (!Array.isArray(scopes) || !scopes.every(isScope)) {
          throw new Error("agent-proc 的服務清單格式不相容。");
        }
        list = { scopes, project };
      } catch (error) {
        list = { error: errorText(error) };
      }
      if (this.closed) return;
      if (this.syncProject(asyncContext)) asyncContext.notify();
      if (version !== this.listVersion) return;
      if (generation !== cacheVersion) {
        this.loadList(asyncContext, true);
        asyncContext.notify();
        return;
      }
      if (!list.error && !pendingMutations.size) {
        listCache.delete(cacheKey);
        listCache.set(cacheKey, { list, time: Date.now() });
        if (listCache.size > CACHE_LIMIT) listCache.delete(listCache.keys().next().value);
      }
      this.list = list;
      asyncContext.notify();
    });
  }

  selectMode(mode, cx) {
    if (mode === this.mode) return;
    this.mode = mode;
    this.resetView();
    this.loadList(cx);
    cx.notify();
  }

  resetView() {
    this.viewVersion++;
    this.selection = null;
    this.outcome = null;
    this.input.blur();
    this.input.set_value("");
    this.inputError = null;
  }

  submitCommand(cx) {
    if (checking() || this.closed || this.busy || this.mode !== "project") return;
    if (this.syncProject(cx) || !this.folder) {
      cx.notify();
      return;
    }
    let argv;
    let name;
    const cwd = this.folder;
    try {
      argv = parseCommand(this.input.value());
      name = commandName(cwd, argv);
    } catch (error) {
      this.inputError = errorText(error);
      cx.notify();
      return;
    }
    this.input.set_value("");
    this.inputError = null;
    this.outcome = null;
    this.mutate(["ensure", name, "--cwd", cwd, "--json", "--", ...argv], cwd, cx, (reply, context) => {
      this.outcome = startOutcome(reply);
      if (isScope(this.outcome.scope) && this.outcome.scope.service_key.service_name === name
        && this.outcome.scope.service_key.domain === DEFAULT_DOMAIN && reply.value.result !== "PORT_CONFLICT") {
        this.selectScope(this.outcome.scope, context, true);
      } else {
        this.outcome.scope = null;
      }
    });
  }

  mutate(args, cwd, cx, complete) {
    const version = this.viewVersion;
    const request = {};
    this.busy = true;
    // 即使窗格關閉、回呼被取消，這段時間也不讓其他窗格快取舊清單。
    pendingMutations.set(request, Date.now() + OPERATION_TIMEOUT_MS);
    invalidateLists();
    cx.spawn(async (context) => {
      const reply = await operation(args, cwd);
      pendingMutations.delete(request);
      invalidateLists();
      if (this.closed) return;
      this.busy = false;
      this.syncProject(context);
      if (version === this.viewVersion) complete(reply, context);
      this.loadList(context, true);
      context.notify();
    });
    cx.notify();
  }

  renderCommand(colors, projectPath) {
    const form = v_flex().gap(7).p(10).rounded(6).bg(colors.raised);
    if (pathKey(projectPath) !== pathKey(this.folder)) {
      form.child(sectionTitle(`執行目錄：${displayPath(this.folder)}`, colors));
    }
    form.child(Input.new(this.input).w_full().h(32).px(8).rounded(5).border_1()
      .border_color(colors.border).bg(colors.surface).text_color(colors.foreground));
    form.child(this.busy ? div().child("正在等待操作結果…")
      : h_flex().child(action("start-service", "啟動服務", colors, (cx) => this.submitCommand(cx))));
    if (this.inputError) form.child(div().text_color(colors.blocked).child(this.inputError));
    return form;
  }

  selectScope(scope, cx, refresh = false) {
    this.viewVersion++;
    this.selection = { scope, readVersion: 0 };
    this.loadSelection(this.selection, cx, refresh);
  }

  loadSelection(selection, cx, refresh = false) {
    const { scope, scope: { scope_id: id } } = selection;
    const version = ++selection.readVersion;
    selection.detail = { loading: true };
    selection.logs = { loading: true };
    cx.notify();

    const requests = {
      detail: ["inspect", id, "--json", ...(refresh ? ["--refresh"] : [])],
      logs: ["logs", id, "--lines", String(LOG_LINES), "--bytes", String(LOG_BYTES), "--json"],
    };
    for (const [kind, args] of Object.entries(requests)) {
      cx.spawn(async (asyncContext) => {
        let result;
        try {
          const value = await query(args);
          const valid = kind === "detail"
            ? sameScope(value, scope)
            : typeof value?.text === "string" && typeof value.truncated === "boolean";
          if (!valid) throw new Error("agent-proc 回傳的資料格式不相容。");
          result = { value };
        } catch (error) {
          result = { error: errorText(error) };
        }
        if (this.closed) return;
        if (this.syncProject(asyncContext)) asyncContext.notify();
        if (this.selection !== selection || version !== selection.readVersion) return;
        selection[kind] = result;
        if (kind === "detail" && result.value && this.outcome?.scope?.scope_id === id) {
          this.outcome.scope = result.value;
        }
        asyncContext.notify();
      });
    }
  }

  previewStop(selection, cx) {
    this.syncProject(cx);
    if (this.closed || this.busy || this.selection !== selection || selection.preview || stopUnavailable(selection)) {
      cx.notify();
      return;
    }
    const preview = { loading: true };
    selection.preview = preview;
    selection.stopMessage = null;
    cx.spawn(async (context) => {
      const { code, value } = await operation(["stop", selection.scope.scope_id, "--dry-run", "--json"]);
      if (this.closed) return;
      this.syncProject(context);
      if (this.selection === selection && selection.preview === preview) {
        const matched = sameScope(value, selection.scope) && value.dry_run === true;
        if (matched && code === 0 && value.stoppable === true && !value.error && !value.unstoppable_reason
          && Array.isArray(value.argv) && Array.isArray(value.members)) {
          selection.preview = { value };
        } else {
          selection.preview = null;
          const reason = (matched && value.unstoppable_reason)
            || ((matched || !value?.scope_id) && value?.error?.message);
          selection.stopMessage = `無法預覽停止：${reason || "未取得可驗證的停止預覽。"}`;
        }
      }
      context.notify();
    });
    cx.notify();
  }

  confirmStop(selection, preview, cx) {
    this.syncProject(cx);
    if (this.closed || this.busy || this.selection !== selection || selection.preview !== preview
      || !preview.value || stopUnavailable(selection)) {
      cx.notify();
      return;
    }
    selection.preview = null;
    const args = ["stop", preview.value.scope_id, "--json"];
    this.mutate(args, undefined, cx, (reply, context) => {
      selection.stopMessage = stopOutcome(reply, selection.scope);
      this.loadSelection(selection, context, true);
    });
  }

  renderStop(selection, colors) {
    const panel = v_flex().gap(7).p(10).rounded(6).bg(colors.raised);
    if (selection.stopMessage) panel.child(div().child(selection.stopMessage));
    if (this.busy) return panel.child(div().child("正在等待操作結果…"));
    const reason = stopUnavailable(selection);
    const preview = selection.preview;
    if (!preview) {
      return panel.child(reason ? div().text_color(colors.muted).child(reason)
        : action("preview-stop", "預覽停止", colors, (cx) => this.previewStop(selection, cx)));
    }
    if (preview.loading) panel.child(div().child("正在預覽停止…"));
    const actions = h_flex().flex_wrap().gap(6);
    if (preview.value) {
      const { scope_id: id, service_key: key, cwd, argv, members } = preview.value;
      panel.child(div().font_semibold().child("停止預覽"))
        .child(div().child(`目標：${key.service_name} · ${id}`))
        .child(div().child(`專案：${this.projectPath(key.project)}`))
        .child(div().child(`執行網域：${key.domain}`))
        .child(div().child(`工作目錄：${cwd ?? "—"}`))
        .child(div().child(`命令引數：${JSON.stringify(argv)}`))
        .child(sectionTitle("受影響程序", colors));
      for (const member of members) {
        panel.child(div().child(`PID ${member.pid}：${member.command ?? "—"}`));
      }
      if (reason) panel.child(div().child(reason));
      else actions.child(action("confirm-stop", "確認停止", colors, (cx) => this.confirmStop(selection, preview, cx)));
    }
    return panel.child(actions.child(action("cancel-stop", "取消預覽", colors, (cx) => {
      if (selection.preview === preview) selection.preview = null;
      cx.notify();
    })));
  }

  projectPath(id) {
    for (const { list } of listCache.values()) {
      if (list.project?.id === id) return displayPath(list.project.root);
    }
    return displayPath(id);
  }

  renderSelection(colors) {
    const { scope, detail, logs } = this.selection;
    const { scope_id: scopeId } = scope;
    const { project, domain, service_name: name } = scope.service_key;
    const current = detail.value ?? scope;
    const panel = v_flex().gap(14)
      .child(action("back", "返回清單", colors, (cx) => {
        this.viewVersion++;
        this.selection = null;
        cx.notify();
      }));
    const facts = v_flex().gap(7).p(13).rounded(6).bg(colors.raised)
      .child(h_flex().items_center().justify_between().gap(8)
        .child(div().flex_1().min_w(0).font_semibold().text_size(18).child(name))
        .child(statusLabel(detail.value?.process_status ?? (detail.loading ? "…" : "UNKNOWN"), colors)))
      .child(scopeMetadata(current, colors))
      .child(selectableText(scopeId, "scope", `Scope：${scopeId}`).text_size(11).text_color(colors.muted));
    if (this.mode === "all") facts.child(div().text_size(12).child(this.projectPath(project)));
    if (domain !== DEFAULT_DOMAIN) facts.child(div().text_size(12).child(`執行網域：${domain}`));
    if (detail.loading) facts.child(div().text_size(12).child("正在查詢詳情…"));
    if (detail.error) facts.child(div().text_size(12).text_color(colors.blocked).child(`無法查詢詳情：${detail.error}`));
    if (detail.value) {
      const { readiness_reason: reason, cwd, root_pid: pid, argv } = detail.value;
      const fields = v_flex().gap(5).pt(7).border_t_1().border_color(colors.border).text_size(12);
      if (reason) fields.child(selectableText(scopeId, "reason", `就緒原因：${reason}`));
      fields.child(selectableText(scopeId, "cwd", `工作目錄：${cwd ?? "—"}`))
        .child(selectableText(scopeId, "pid", `根程序 PID：${pid ?? "—"}`))
        .child(selectableText(scopeId, "argv", `命令引數：${JSON.stringify(argv ?? [])}`));
      facts.child(fields);
    }

    const logHeader = h_flex().flex_wrap().items_center().gap(6)
      .child(sectionTitle("最近日誌", colors))
      .child(div().flex_1().min_w(0).text_size(11).text_color(colors.muted).child(`上限 ${LOG_LINES} 行 · ${LOG_BYTES / 1024} KiB`));
    const logSection = v_flex().gap(7).min_w(0).child(logHeader);
    if (logs.loading) logSection.child(div().child("正在讀取日誌…"));
    if (logs.error) logSection.child(notice("無法讀取日誌", logs.error, colors, colors.blocked));
    if (logs.value) {
      const { source, text, truncated } = logs.value;
      if (source) logSection.child(div().text_size(11).text_color(colors.muted).child(`來源：${source}`));
      if (truncated) logSection.child(div().text_size(11).text_color(colors.working).child("日誌已截斷。"));
      logSection.child(div().w_full().min_w(0).overflow_hidden().p(12).rounded(6).bg(colors.chrome)
        .text_size(12).line_height("18px").whitespace_normal()
        .child(selectableText(scopeId, "logs", cleanLog(text) || "沒有日誌。")));
    }
    return panel.child(facts).child(this.renderStop(this.selection, colors)).child(logSection);
  }

  renderList(colors) {
    if (!this.list) return notice("無法判定本機專案", "來源終端可能已關閉或沒有可用的工作目錄。可切到「全部專案」。", colors);
    if (this.list.loading) return notice("正在查詢服務…", "讀取 agent-proc 清單。", colors);
    if (this.list.error) return notice(`無法查詢服務：${this.list.error}`, "確認 CLI 與 supervisor 後可重新整理。", colors, colors.blocked);
    if (!this.list.scopes.length) return notice("沒有服務紀錄。", "目前範圍沒有已登記的服務。", colors);
    const groups = v_flex().gap(16);
    for (const [project, domains] of serviceGroups(this.list.scopes)) {
      const section = v_flex().gap(7);
      if (this.mode === "all") section.child(sectionTitle(this.projectPath(project), colors));
      for (const [domain, scopes] of domains) {
        if (domain !== DEFAULT_DOMAIN) section.child(sectionTitle(`執行網域：${domain}`, colors));
        for (const scope of scopes) {
          section.child(serviceRow(scope, colors, (cx) => this.selectScope(scope, cx)));
        }
      }
      groups.child(section);
    }
    return groups;
  }

  render(cx) {
    const colors = theme();
    if (this.status) return this.renderStatus(cx, colors);
    if (this.overlay) {
      return v_flex().size_full().bg(colors.surface).text_color(colors.foreground).p(12)
        .child(this.splitError
          ? notice("無法開啟服務窗格", this.splitError, colors, colors.blocked)
          : div().child("正在開啟右側服務窗格…"));
    }
    expireMutations();
    this.syncProject(cx);
    if (this.cacheVersion !== cacheVersion) {
      this.loadList(cx, true);
      if (this.selection && !this.busy) this.loadSelection(this.selection, cx, true);
    }
    const root = this.list?.project?.root ?? this.folder;
    const all = this.mode === "all";
    const heading = all ? "全部專案" : root ? displayPath(root) : "目前專案";
    const count = this.list?.scopes?.length;
    const inset = this.source ? 10 : 16;
    const tools = h_flex().flex_wrap().gap(6)
      .child(action("refresh", "重新整理", colors, (context) => {
        if (!this.syncProject(context)) {
          this.loadList(context, true);
          if (this.selection) this.loadSelection(this.selection, context, true);
          else if (this.outcome?.scope) this.selectScope(this.outcome.scope, context, true);
        }
        context.notify();
      }));
    const header = v_flex().px(inset).py(12).gap(10).bg(colors.chrome)
      .border_b_1().border_color(colors.border)
      .child(h_flex().flex_wrap().items_center().justify_between().gap(8)
        .child(v_flex().gap(1)
          .child(div().font_semibold().text_size(20).child("agent-proc 服務"))
          .child(div().text_size(10).text_color(colors.accent).child("SERVICE REGISTRY")))
        .child(tools))
      .child(h_flex().flex_wrap().gap(6).children([
        action("project", "目前專案", colors, (context) => this.selectMode("project", context), !all),
        action("all", "全部專案", colors, (context) => this.selectMode("all", context), all),
      ]))
      .child(h_flex().items_center().gap(8)
        .child(div().flex_1().min_w(0).text_size(12).text_color(colors.muted).child(heading))
        .child(div().text_size(11).text_color(colors.dim).child(count === undefined ? "" : `${count} 項服務`)));
    const content = v_flex().id(this.selection ? "service-details" : "service-list").flex_1().min_h(0)
      .overflow_y_scrollbar().p(inset).gap(12);
    if (!all && this.folder) content.child(this.renderCommand(colors, root));
    if (this.outcome) {
      content.child(notice("操作結果", outcomeMessage(this.outcome), colors));
      if (!this.selection && this.outcome.scope) {
        const { scope } = this.outcome;
        content.child(action("last-result", "查看本次啟動結果", colors, (cx) => this.selectScope(scope, cx, true)));
      }
    }
    content.child(this.selection ? this.renderSelection(colors) : this.renderList(colors));
    return v_flex().size_full().bg(colors.surface).text_color(colors.foreground).text_size(13)
      .child(header)
      .child(content);
  }
}
