import { div, View } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, closeOverlay, exec, focused, panes, props, run, spaces, theme } from "herdr";

const CLI = "agent-proc";
const MOD_NAME = "agent-proc-services";
const QUERY_TIMEOUT_MS = 10000;
const SPLIT_TIMEOUT_MS = 5000;
const LOG_LINES = 100;
const LOG_BYTES = 16384;
const EXEC_NOT_FOUND = /ENOENT|not found|no such file|os error 2\b|找不到指定的檔案/i;
const WINDOWS_PATH = /^(?:[A-Za-z]:[\\/]|[\\/]{2})/;
const DEFAULT_DOMAIN = "local";
const CACHE_TTL_MS = 60000;
const CACHE_LIMIT = 32;

// Herdr 重開面板時會建立新 View；同一個 App 內仍可共用最近的清單。
const listCache = new Map();
const pendingSplits = new Map();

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
  return { spaceId: space?.id ?? null, folder };
}

function displayPath(path) {
  if (!WINDOWS_PATH.test(path)) return path;
  return path.replace(/\//g, "\\").replace(/^[a-z]:/, (drive) => drive.toUpperCase());
}

function pathKey(path) {
  const displayed = displayPath(path);
  return WINDOWS_PATH.test(path) ? displayed.toLowerCase() : displayed;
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

function errorText(error) {
  return error instanceof Error ? error.message : String(error);
}

function isScope(scope) {
  const key = scope?.service_key;
  return typeof scope?.scope_id === "string" && typeof key?.project === "string"
    && typeof key.domain === "string" && typeof key.service_name === "string";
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
    this.source = instance?.source ?? null;
    this.overlay = instance?.overlay ?? null;
    this.splitRequest = null;
    this.splitError = null;
    this.mode = "project";
    this.spaceId = null;
    this.folder = null;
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
    pendingSplits.delete(this.splitRequest);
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
    const { spaceId, folder } = activeProject(this.source);
    if (this.spaceId === spaceId && this.folder === folder) return false;
    this.spaceId = spaceId;
    this.folder = folder;
    if (this.mode === "project") {
      this.loadList(cx);
      return true;
    }
    return false;
  }

  loadList(cx, refresh = false) {
    const version = ++this.listVersion;
    const folder = this.folder;
    const all = this.mode === "all";
    this.list = null;
    this.selection = null;
    if (checking() || (!all && !folder)) return;
    const cacheKey = all ? "all" : `project:${pathKey(folder)}`;
    const cached = listCache.get(cacheKey);
    if (!refresh && cached && Date.now() - cached.time < CACHE_TTL_MS) {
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
      if (this.syncProject(asyncContext)) asyncContext.notify();
      if (version !== this.listVersion) return;
      if (!list.error) {
        listCache.delete(cacheKey);
        listCache.set(cacheKey, { list, time: Date.now() });
        if (listCache.size > CACHE_LIMIT) listCache.delete(listCache.keys().next().value);
      }
      this.list = list;
      asyncContext.notify();
    });
  }

  selectMode(mode, cx) {
    this.mode = mode;
    this.loadList(cx);
    cx.notify();
  }

  selectScope(scope, cx) {
    const { scope_id: id } = scope;
    const selection = { scope, detail: { loading: true }, logs: { loading: true } };
    this.selection = selection;
    cx.notify();

    const requests = {
      detail: ["inspect", id, "--json"],
      logs: ["logs", id, "--lines", String(LOG_LINES), "--bytes", String(LOG_BYTES), "--json"],
    };
    for (const [kind, args] of Object.entries(requests)) {
      cx.spawn(async (asyncContext) => {
        let result;
        try {
          const value = await query(args);
          const valid = kind === "detail"
            ? isScope(value) && value.scope_id === id
            : typeof value?.text === "string" && typeof value.truncated === "boolean";
          if (!valid) throw new Error("agent-proc 回傳的資料格式不相容。");
          result = { value };
        } catch (error) {
          result = { error: errorText(error) };
        }
        if (this.syncProject(asyncContext)) asyncContext.notify();
        if (this.selection !== selection) return;
        selection[kind] = result;
        asyncContext.notify();
      });
    }
  }

  projectPath(id) {
    for (const { list } of listCache.values()) {
      if (list.project?.id === id) return displayPath(list.project.root);
    }
    return displayPath(id);
  }

  renderSelection(colors) {
    const { scope, detail, logs } = this.selection;
    const { project, domain, service_name: name } = scope.service_key;
    const current = detail.value ?? scope;
    const panel = v_flex().gap(14)
      .child(action("back", "返回清單", colors, (cx) => {
        this.selection = null;
        cx.notify();
      }));
    const facts = v_flex().gap(7).p(13).rounded(6).bg(colors.raised)
      .child(h_flex().items_center().justify_between().gap(8)
        .child(div().flex_1().min_w(0).font_semibold().text_size(18).child(name))
        .child(statusLabel(current.process_status, colors)))
      .child(scopeMetadata(current, colors))
      .child(div().text_size(11).text_color(colors.muted).child(`Scope：${scope.scope_id}`));
    if (this.mode === "all") facts.child(div().text_size(12).child(this.projectPath(project)));
    if (domain !== DEFAULT_DOMAIN) facts.child(div().text_size(12).child(`執行網域：${domain}`));
    if (detail.loading) facts.child(div().text_size(12).child("正在查詢詳情…"));
    if (detail.error) facts.child(div().text_size(12).text_color(colors.blocked).child(`無法查詢詳情：${detail.error}`));
    if (detail.value) {
      const { readiness_reason: reason, cwd, root_pid: pid, argv } = detail.value;
      const fields = v_flex().gap(5).pt(7).border_t_1().border_color(colors.border).text_size(12);
      if (reason) fields.child(div().child(`就緒原因：${reason}`));
      fields.child(div().child(`工作目錄：${cwd ?? "—"}`))
        .child(div().child(`根程序 PID：${pid ?? "—"}`))
        .child(div().child(`命令引數：${JSON.stringify(argv ?? [])}`));
      facts.child(fields);
    }

    const logSection = v_flex().gap(7)
      .child(h_flex().flex_wrap().justify_between().gap(6)
        .child(sectionTitle("最近日誌", colors))
        .child(div().text_size(11).text_color(colors.muted).child(`上限 ${LOG_LINES} 行 · ${LOG_BYTES / 1024} KiB`)));
    if (logs.loading) logSection.child(div().child("正在讀取日誌…"));
    if (logs.error) logSection.child(notice("無法讀取日誌", logs.error, colors, colors.blocked));
    if (logs.value) {
      const { source, text, truncated } = logs.value;
      if (source) logSection.child(div().text_size(11).text_color(colors.muted).child(`來源：${source}`));
      if (truncated) logSection.child(div().text_size(11).text_color(colors.working).child("日誌已截斷。"));
      logSection.child(div().p(12).rounded(6).bg(colors.chrome).text_size(12)
        .line_height(18).child(text || "沒有日誌。"));
    }
    return panel.child(facts).child(logSection);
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
    if (this.overlay) {
      return v_flex().size_full().bg(colors.surface).text_color(colors.foreground).p(12)
        .child(this.splitError
          ? notice("無法開啟服務窗格", this.splitError, colors, colors.blocked)
          : div().child("正在開啟右側服務窗格…"));
    }
    this.syncProject(cx);
    const root = this.list?.project?.root ?? this.folder;
    const all = this.mode === "all";
    const heading = all ? "全部專案" : root ? displayPath(root) : "目前專案";
    const count = this.list?.scopes?.length;
    const inset = this.source ? 10 : 16;
    const tools = h_flex().flex_wrap().gap(6)
      .child(action("refresh", "重新整理", colors, (context) => {
        this.loadList(context, true);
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
        .child(div().text_size(11).text_color(colors.dim).child(count === undefined ? "唯讀" : `${count} 項服務`)));
    return v_flex().size_full().bg(colors.surface).text_color(colors.foreground).text_size(13)
      .child(header)
      .child(v_flex().id(this.selection ? "service-details" : "service-list").flex_1().min_h(0)
        .overflow_y_scrollbar().p(inset).child(this.selection ? this.renderSelection(colors) : this.renderList(colors)));
  }
}
