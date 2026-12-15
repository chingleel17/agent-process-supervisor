// 先執行 cargo build --workspace，再執行：
// node --experimental-vm-modules --test scripts/test-herdr-app-service-mod.mjs
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, readFile, rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { SourceTextModule, SyntheticModule } from "node:vm";

const run = promisify(execFile);
const suffix = process.platform === "win32" ? ".exe" : "";
const cli = resolve(`target/debug/agent-proc${suffix}`);
const fixture = resolve(`target/debug/agent-proc-fixture${suffix}`);
const mod = await readFile(new URL("../mods/agent-proc-services/main.js", import.meta.url), "utf8");

function element() {
  const children = [];
  const node = new Proxy({ nodes: children, identifier: null }, {
    get(target, key) {
      if (key in target) return target[key];
      return (...args) => {
        if (key === "child") children.push(args[0]);
        if (key === "children") children.push(...args[0]);
        if (key === "id") target.identifier = args[0];
        if (key === "on_click") target.click = args[0];
        if (key === "selectable") target.isSelectable = args[0];
        return node;
      };
    },
  });
  return node;
}

function descendants(node) {
  return typeof node === "string" ? [node] : [node, ...node.nodes.flatMap(descendants)];
}

const htmlCharacters = { "&amp;": "&", "&lt;": "<", "&gt;": ">", "&quot;": '"', "&#39;": "'" };

async function loadView(herdr) {
  const exports = {
    crypto: { createHash },
    "gpui-kit": { div: element, View: class {} },
    "gpui-base": {
      h_flex: element, v_flex: element,
      TextView: {
        html(id, html) {
          const text = html.replace(/^<textarea>\n?/, "").replace(/<\/textarea>$/, "")
            .replace(/&(amp|lt|gt|quot|#39);/g, (entity) => htmlCharacters[entity]);
          return Object.assign(element().id(id).child(text), { html });
        },
      },
      InputState: {
        new() {
          let text = "";
          return { value: () => text, set_value: (value) => { text = value; }, blur() {}, release() {} };
        },
      },
      Input: { new: (input) => Object.assign(element(), { input }) },
    },
    herdr: {
      checking: () => false, theme: () => ({}),
      panes: () => [], focused: () => null, props: () => null, exec() {}, run() {}, closeOverlay() {},
      window: () => null, ...herdr,
    },
  };
  const module = new SourceTextModule(mod);
  await module.link((name) => new SyntheticModule(Object.keys(exports[name]), function () {
    for (const [key, value] of Object.entries(exports[name])) this.setExport(key, value);
  }));
  await module.evaluate();
  const createView = (props, ctx) => {
    const view = new module.namespace.default();
    view.init(props, ctx);
    return view;
  };
  return Object.assign(createView, module.namespace);
}

test("短命令解析與版本固定的自動命名", async () => {
  const { parseCommand, commandName } = await loadView({ spaces: () => [] });
  const argv = parseCommand(String.raw`"C:\tools x\run.exe" '' 'C:\專案 x\' "a|b" $HOME *.js`);
  assert.deepEqual([...argv], ["C:\\tools x\\run.exe", "", "C:\\專案 x\\", "a|b", "$HOME", "*.js"]);
  assert.deepEqual([...parseCommand(`npm "run" 'dev'`)], ["npm", "run", "dev"]);
  for (const invalid of ["", " \t", '"" dev', '"npm', "npm\nrun", "a|b", "a && b", "a;b", "a<b", "a>b"]) {
    assert.throws(() => parseCommand(invalid), Error);
  }
  const cwd = "C:/WORK/專案";
  const expected = createHash("sha256").update(JSON.stringify(["c:\\work\\專案", [...argv]])).digest("hex");
  assert.equal(commandName(cwd, argv), `cmd-${expected.slice(0, 32)}`);
  assert.equal(commandName("C:\\work\\專案", argv), commandName(cwd, argv));
  assert.equal(commandName(cwd, parseCommand(`npm 'run' dev`)), commandName(cwd, parseCommand(`npm run "dev"`)));
  assert.notEqual(commandName(`${cwd}/frontend`, argv), commandName(`${cwd}/backend`, argv));
});

test("命令面板直接開啟右側窗格，失敗時只顯示原因", async () => {
  let focus = { space: "space", tab: "tab", pane: null, terminal: "other", cwd: "/project" };
  const calls = [];
  const closed = [];
  const timers = [];
  let instanceProps;
  const context = {
    notify() {},
    spawn() {},
    timer: { after(_delay, callback) { timers.push(() => callback(context)); } },
  };
  const createView = await loadView({
    focused: () => focus,
    spaces: () => [{ id: "space", machine: null, tabs: [{ id: "tab" }] }],
    panes: () => [{ pane: "terminal-pane", tab: "tab", terminal: "t1", cwd: "/project" }],
    props: () => instanceProps,
    run(command, args) { calls.push({ command, args }); },
    closeOverlay(id) { closed.push(id); },
  });
  const mount = (props) => {
    instanceProps = props;
    return createView(undefined, context);
  };
  const launch = () => {
    const launcher = mount({ overlay: "overlay" });
    timers.shift()();
    return launcher;
  };
  const tree = (view) => descendants(view.render(context));

  const invalid = launch();
  assert.ok(tree(invalid).some((el) => typeof el === "string" && el.includes("請先將焦點")));
  assert.equal(calls.length, 0);
  focus = { ...focus, terminal: "t1" };
  const timedOut = launch();
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0], {
    command: "pane.split",
    args: {
      pane: "terminal-pane",
      direction: "right",
      mod: "agent-proc-services",
      props: { source: { terminal: "t1", space: "space", tab: "tab" }, splitRequest: calls[0].args.props.splitRequest },
    },
  });
  assert.deepEqual(closed, []);
  timers.shift()();
  assert.ok(tree(timedOut).some((el) => typeof el === "string" && el.includes("未能確認")));
  assert.deepEqual(closed, []);
  mount(calls[0].args.props);
  assert.equal(timers.length, 0);

  launch();
  const split = mount(calls[1].args.props);
  assert.deepEqual(closed, []);
  timers.pop()();
  assert.deepEqual(closed, ["overlay"]);
  assert.ok(!tree(split).some((el) => el.identifier === "open-split"));
  timers.shift()();
  assert.deepEqual(closed, ["overlay"]);
});

test("同名服務的專案切換、scope 查詢及關閉後保留服務", async (t) => {
  await mkdir("target", { recursive: true });
  const root = await mkdtemp(resolve("target/herdr-mod-"));
  const a = join(root, "專案 A");
  const b = join(root, "專案 B");
  const nested = join(a, "nested");
  const empty = join(root, "空專案");
  const env = { ...process.env, AGENT_PROC_STATE_DIR: join(root, "state"), AGENT_PROC_RUNTIME_DIR: join(root, "runtime") };
  const invoke = (args) => run(cli, args, { env, timeout: 10000 });
  const json = async (...args) => JSON.parse((await invoke([...args, "--json"])).stdout);
  let running;
  t.after(async () => {
    try {
      if (running) await json("stop", running);
    } finally {
      try {
        await json("daemon", "stop");
      } finally {
        await rm(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
      }
    }
  });
  await Promise.all([a, b, empty].map((folder) => mkdir(folder)));
  await mkdir(nested);
  await Promise.all([a, b, empty].map((folder) => run("git", ["init", "--quiet", folder])));
  await json("daemon", "start");
  const ensure = (folder, command, args = [], domain = "local") => invoke([
    "ensure", "same-name", "--project", folder, "--cwd", folder, "--surface", "managed",
    "--domain", domain, "--json", "--", command, ...args,
  ]);
  running = JSON.parse((await ensure(a, fixture, ["--exit-after-secs", "120"])).stdout).scope_id;
  await assert.rejects(ensure(b, join(root, `missing${suffix}`), [], "staging"));
  const all = (await json("list", "--all")).scopes;
  assert.equal(all.length, 2);
  const failed = all.find((scope) => scope.scope_id !== running);
  assert.equal(failed.process_status, "FAILED");
  assert.equal(all.find((scope) => scope.scope_id === running).process_status, "RUNNING");

  let releaseA;
  const holdA = new Promise((resolveHold) => { releaseA = resolveHold; });
  let blocked = false;
  let space = { id: "workspace", active: true, machine: null, folder: empty, tabs: [{ id: "tab-a" }, { id: "tab-b" }] };
  let cwd = nested;
  let panes = [
    { pane: "pane-a", tab: "tab-a", terminal: "terminal-a", cwd: nested },
    { pane: "pane-b", tab: "tab-b", terminal: "terminal-b", cwd: b },
  ];
  const requested = [];
  const tasks = [];
  const context = {
    notify() {},
    spawn(callback) { tasks.push(callback(context)); },
  };
  const createView = await loadView({
    spaces: () => [space],
    focused: () => ({ space: space.id, terminal: "t1", cwd }),
    panes: () => panes,
    async exec(command, args, options) {
      assert.equal(command, "agent-proc");
      requested.push([...args]);
      let result;
      try {
        result = { code: 0, ...await run(cli, args, { env, ...options }) };
      } catch (error) {
        result = { code: error.code, stdout: error.stdout, stderr: error.stderr };
      }
      if (args[0] === "list" && options.cwd === nested && !blocked) {
        blocked = true;
        await holdA;
      }
      return result;
    },
  });
  let view = createView();
  const render = () => descendants(view.render(context));
  const output = () => render().filter((item) => typeof item === "string").join("\n");
  const click = (id) => {
    const button = render().find((node) => node.identifier === id);
    assert.ok(button, `找不到操作：${id}`);
    const previousTasks = tasks.length;
    button.click(null, context);
    return Promise.all(tasks.slice(previousTasks));
  };
  assert.match(output(), /正在查詢服務/);
  cwd = b;
  assert.match(output(), /正在查詢服務/);
  await tasks[1];
  assert.match(output(), /same-name\nFAILED/);
  releaseA();
  await tasks[0];
  assert.match(output(), /same-name\nFAILED/);
  assert.doesNotMatch(output(), /RUNNING/);

  cwd = nested;
  assert.match(output(), /正在查詢服務/);
  await tasks.at(-1);
  const projectView = output();
  assert.match(projectView, /same-name\nRUNNING/);
  assert.ok(projectView.includes(a));
  assert.equal(projectView.split(a).length, 3);
  assert.ok(projectView.includes(`執行目錄：${nested}`));
  assert.doesNotMatch(projectView, /執行網域：local/);
  cwd = b;
  const calls = requested.length;
  assert.match(output(), /執行網域：staging/);
  assert.match(output(), /same-name\nFAILED/);
  cwd = nested;
  view = createView();
  assert.match(output(), /same-name\nRUNNING/);
  assert.equal(requested.length, calls);
  await click("refresh");
  assert.deepEqual(requested.at(-1), ["list", "--json", "--refresh"]);

  cwd = empty;
  assert.match(output(), /正在查詢服務/);
  await tasks.at(-1);
  assert.match(output(), /沒有服務紀錄/);
  const beforeRemote = requested.length;
  space = { ...space, machine: "remote", folder: a };
  cwd = nested;
  assert.match(output(), /無法判定本機專案/);
  assert.equal(requested.length, beforeRemote);

  await click("all");
  assert.match(output(), /same-name\nRUNNING/);
  assert.match(output(), /same-name\nFAILED/);
  await click(`scope-${failed.scope_id}`);
  assert.ok(output().includes(`Scope：${failed.scope_id}`));
  assert.match(output(), /FAILED/);
  assert.ok(requested.some((args) => args[0] === "inspect" && args[1] === failed.scope_id));

  await click("back");
  await click(`scope-${running}`);
  assert.match(output(), /根程序 PID：\d+/);
  assert.deepEqual(requested.at(-1), ["logs", running, "--lines", "100", "--bytes", "16384", "--json"]);
  const beforeClose = await json("inspect", running);
  await click("refresh");
  assert.match(output(), /RUNNING/);

  // 模擬兩個已掛載的服務窗格；焦點保留在無關的終端。
  space = { ...space, machine: null };
  cwd = empty;
  const beforeSplit = requested.length;
  const splitA = createView({ source: { space: space.id, tab: "tab-a", terminal: "terminal-a" } }, context);
  const splitB = createView({ source: { space: space.id, tab: "tab-b", terminal: "terminal-b" } }, context);
  view = splitA;
  assert.match(output(), /same-name\nRUNNING/);
  await click(`scope-${running}`);
  assert.match(output(), /最近日誌/);
  view = splitB;
  assert.match(output(), /same-name\nFAILED/);
  assert.deepEqual(requested.slice(beforeSplit).map(([command]) => command), ["inspect", "logs"]);
  panes = panes.filter((pane) => pane.pane !== "pane-a");
  view = splitA;
  const beforeSourceLost = requested.length;
  assert.match(output(), /無法判定本機專案/);
  assert.equal(requested.length, beforeSourceLost);
  assert.ok(!render().some((el) => el.identifier === "choose-project"));
  await click("all");
  assert.match(output(), /same-name\nFAILED/);
  assert.equal(panes[0].terminal, "terminal-b");

  // 卸載測試窗格，再以外部 CLI 核對是否仍為同一程序。
  splitA.close();
  splitB.close();
  view = null;
  const stillRunning = await json("inspect", running, "--refresh");
  assert.equal(stillRunning.process_status, "RUNNING");
  assert.ok(beforeClose.root_pid > 0);
  assert.equal(stillRunning.root_pid, beforeClose.root_pid);
  assert.ok(requested.every(([command]) => ["list", "inspect", "logs"].includes(command)));
});

test("空專案可輸入；失效來源和改變的目錄不接收原草稿", async () => {
  let folder = "/project/frontend";
  const calls = [];
  const pending = [];
  const cx = { notify() {}, spawn(callback) { pending.push(callback(cx)); } };
  const createView = await loadView({
    spaces: () => [{ id: "s", machine: null, tabs: [{ id: "tab" }] }],
    panes: () => folder ? [{ tab: "tab", terminal: "t1", cwd: folder }] : [],
    async exec(_command, args) {
      calls.push(args[0]);
      const project = args.includes("--all") ? undefined : { root: folder };
      return { code: 0, stdout: JSON.stringify({ scopes: [], project }) };
    },
  });
  const view = createView({ source: { space: "s", tab: "tab", terminal: "t1" } }, cx);
  const render = () => descendants(view.render(cx));
  const find = (id) => render().find((node) => node.identifier === id);
  render();
  await Promise.all(pending);
  assert.ok(render().includes("沒有服務紀錄。"));
  assert.ok(render().includes(folder));
  assert.ok(!render().includes(`執行目錄：${folder}`));
  const { input } = render().find((node) => Object.hasOwn(node, "input"));
  input.set_value("npm run dev");
  const submit = find("start-service").click;
  folder = "/project/other";
  submit(null, cx);
  assert.equal(input.value(), "");
  assert.ok(render().includes(folder));
  assert.ok(!render().includes(`執行目錄：${folder}`));
  input.set_value("npm run dev");
  find("all").click(null, cx);
  assert.equal(find("start-service"), undefined);
  submit(null, cx);
  find("project").click(null, cx);
  assert.equal(input.value(), "");
  input.set_value("npm run dev");
  folder = null;
  submit(null, cx);
  assert.equal(input.value(), "");
  assert.equal(find("start-service"), undefined);
  await Promise.all(pending);
  assert.ok(calls.every((command) => command === "list"));
});

test("缺少 CLI 與查詢錯誤各自呈現", async () => {
  let result;
  const spaces = () => [{ id: "local", active: true, machine: null, folder: "/local" }];
  const createView = await loadView({
    spaces,
    focused: () => ({ space: "local", terminal: "t1", cwd: "/local" }),
    async exec() {
      if (!result) throw new Error("No such file or directory (os error 2)");
      return result;
    },
  });
  const view = createView();
  let pending;
  const context = { notify() {}, spawn(callback) { pending = callback(context); } };
  const output = () => descendants(view.render(context)).filter((item) => typeof item === "string").join("\n");
  output();
  await pending;
  assert.match(output(), /無法執行 agent-proc/);
  result = { code: 2, stderr: "fixture query failed", stdout: "" };
  view.loadList(context);
  await pending;
  assert.match(output(), /無法查詢服務：fixture query failed/);
});

test("狀態欄計數執行中服務、呈現錯誤並以 mod.open 開啟面板", async () => {
  let result;
  const calls = [];
  const runs = [];
  const timers = [];
  const createView = await loadView({
    theme: () => ({ idle: "green", dim: "gray", blocked: "red" }),
    spaces: () => [],
    props: () => ({ role: "status" }),
    async exec(command, args) {
      calls.push([command, ...args]);
      if (!result) throw new Error("No such file or directory (os error 2)");
      return result;
    },
    run(command, args) { runs.push({ command, args }); },
  });
  let pending;
  const context = {
    notify() {},
    spawn(callback) { pending = callback(context); },
    timer: { every(delay, callback) { timers.push({ delay, callback }); } },
  };
  const view = createView(undefined, context);
  assert.equal(timers.length, 1);
  assert.equal(timers[0].delay, 10000);
  const text = () => descendants(view.render(context)).filter((item) => typeof item === "string").join("\n");
  assert.equal(text(), "— proc");
  await pending;
  assert.equal(text(), "— proc");
  assert.equal(view.status.error.includes("找不到 agent-proc"), true);
  assert.deepEqual(calls[0], ["agent-proc", "list", "--all", "--json"]);

  const scope = (status) => ({ process_status: status });
  result = { code: 0, stderr: "", stdout: JSON.stringify({ scopes: ["RUNNING", "FAILED", "RUNNING", "STOPPED"].map(scope) }) };
  timers[0].callback(context);
  await pending;
  assert.equal(text(), "2 proc");
  assert.equal(view.status.error, null);
  assert.equal(calls.length, 2);

  const root = view.render(context);
  root.click();
  assert.deepEqual(runs, [{ command: "mod.open", args: { name: "agent-proc-services" } }]);
});

test("實際 daemon：背景啟動、重用、衝突與自然退出後按 scope 刷新", async (t) => {
  await mkdir("target", { recursive: true });
  const root = await mkdtemp(resolve("target/herdr-start-"));
  const cwd = join(root, "frontend");
  const env = { ...process.env, AGENT_PROC_STATE_DIR: join(root, "state"), AGENT_PROC_RUNTIME_DIR: join(root, "runtime") };
  const runCli = (args, options = {}) => run(cli, args, { env, timeout: 10000, ...options });
  const json = async (...args) => JSON.parse((await runCli([...args, "--json"])).stdout);
  const scopes = new Set();
  t.after(async () => {
    try {
      for (const id of scopes) await runCli(["stop", id, "--json"]).catch(() => {});
      await json("daemon", "stop");
    } finally {
      await rm(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
    }
  });
  await mkdir(cwd);
  await run("git", ["init", "--quiet", root]);
  await json("daemon", "start");

  const commands = [];
  const pending = [];
  const cx = { notify() {}, spawn(callback) { pending.push(callback(cx)); } };
  const createView = await loadView({
    focused: () => ({ space: "workspace", terminal: "t1", cwd }),
    spaces: () => [{ id: "workspace", machine: null }],
    async exec(_command, args, options) {
      commands.push([...args]);
      try {
        assert.equal(options.cwd, args[0] === "ensure" || args[0] === "list" ? cwd : undefined);
        return { code: 0, ...await runCli(args, options) };
      } catch (error) {
        if (!error.stdout) throw error;
        return { code: error.code, stdout: error.stdout };
      }
    },
  });
  const view = createView();
  const render = () => descendants(view.render(cx));
  const text = () => render().filter((node) => typeof node === "string").join("\n");
  const drain = async () => {
    while (pending.length) await Promise.all(pending.splice(0));
  };
  const click = async (id) => {
    const node = render().find((item) => item.identifier === id);
    assert.ok(node, `找不到操作：${id}`);
    node.click(null, cx);
    await drain();
  };
  const submit = async (args) => {
    render().find((node) => Object.hasOwn(node, "input")).input.set_value(`"${fixture}" ${args.join(" ")}`);
    await click("start-service");
  };
  render();
  await drain();

  const long = ["--exit-after-secs", "60"];
  await submit(long);
  const id = view.selection.scope.scope_id;
  scopes.add(id);
  assert.match(text(), /已啟動/);
  assert.match(text(), /RUNNING/);
  await submit(long);
  assert.match(text(), /已在執行/);
  assert.equal(view.selection.scope.scope_id, id);
  const name = createView.commandName(cwd, [fixture, ...long]);
  assert.deepEqual(commands.filter(([command]) => command === "ensure"), [
    ["ensure", name, "--cwd", cwd, "--json", "--", fixture, ...long],
    ["ensure", name, "--cwd", cwd, "--json", "--", fixture, ...long],
  ]);

  const short = ["--exit-after-secs", "1"];
  const conflict = ["--exit-after-secs", "3"];
  const conflictName = createView.commandName(cwd, [fixture, ...conflict]);
  const seeded = JSON.parse((await runCli([
    "ensure", conflictName, "--cwd", cwd, "--json", "--", fixture, "--exit-after-secs", "59",
  ], { cwd })).stdout);
  scopes.add(seeded.scope_id);
  await submit(conflict);
  assert.match(text(), /啟動衝突（SERVICE_CONFLICT）/);
  assert.equal(commands.filter(([command, key]) => command === "ensure" && key === conflictName).length, 1);

  await submit(short);
  const shortId = view.selection.scope.scope_id;
  scopes.add(shortId);
  await delay(1200);
  await click("back");
  await click("refresh");
  assert.equal(view.selection.scope.scope_id, shortId);
  assert.match(text(), /\b(?:STOPPED|FAILED)\b/);
  assert.match(text(), /本次服務(?:已結束|執行失敗)/);
  assert.ok(commands.some(([command, id, , refresh]) => command === "inspect" && id === shortId && refresh === "--refresh"));
  assert.equal(commands.filter(([command]) => command === "ensure").length, 4);

  await click("back");
  await click(`scope-${id}`);
  await click("preview-stop");
  await click("confirm-stop");
  assert.match(text(), /已停止服務/);
  assert.equal((await json("inspect", id)).process_status, "STOPPED");
  scopes.delete(id);
});

function service(id, project, fields = {}) {
  return {
    scope_id: id, service_key: { project, domain: "local", service_name: "web" },
    process_status: "RUNNING", readiness: "READY", ownership: "MANAGED", stoppable: true,
    cwd: project, argv: ["npm", "run", "dev"], ...fields,
  };
}

function stopReply(scope, dryRun, fields = {}) {
  return {
    ...scope, dry_run: dryRun, members: [{ pid: 123, command: "npm run dev" }],
    cleanup: { complete: !dryRun },
    ...(!dryRun ? { process_status: "STOPPED", stoppable: false } : {}),
    ...fields,
  };
}

async function panelHarness(exec, sourceProject = "/project/a") {
  const pending = [];
  const calls = [];
  const cx = { notify() {}, spawn(callback) { pending.push(callback(cx)); } };
  const mount = await loadView({
    focused: () => ({ space: "workspace", terminal: "t1", cwd: sourceProject }),
    spaces: () => [{ id: "workspace", machine: null }],
    async exec(_command, args, options) {
      calls.push([...args]);
      const result = await exec([...args], options);
      return { code: result.code ?? 0, stdout: JSON.stringify(result.body ?? result) };
    },
  });
  const newPanel = () => {
    const view = mount();
    const render = () => descendants(view.render(cx));
    const button = (id) => render().find((node) => node.identifier === id)?.click;
    return {
      view, render, button,
      text: () => render().filter((node) => typeof node === "string").join("\n"),
      click(id) {
        const handler = button(id);
        assert.ok(handler, `找不到操作：${id}`);
        handler(null, cx);
      },
    };
  };
  return {
    newPanel, calls, cx,
    setProject: (project) => { sourceProject = project; },
    async drain() {
      while (pending.length) await Promise.all(pending.splice(0));
    },
  };
}

test("日誌移除終端機跳脫碼並收斂空行，詳情和日誌可選取且跳脫 HTML", async () => {
  const special = `<b title="x">'&</textarea>`;
  const escaped = "&lt;b title=&quot;x&quot;&gt;&#39;&amp;&lt;/textarea&gt;";
  const a = service("scope-a", "/project/a", {
    root_pid: 4242, readiness_reason: special, cwd: `/project/a/${special}`, argv: ["run", special],
  });
  const b = service("scope-b", "/project/a", { readiness_reason: "ready" });
  const raw = `\r\n\x1b[32m09:29:47\x1b[0m SSR ok\r\n\x1b]0;title\x07\n\n\n\n\t  \x1b[41m\x1b[1m ERROR \x1b[0m boom ${special}\n\n`;
  const logPrefix = "\n09:29:47 SSR ok\n\n\t   ERROR  boom ";
  const harness = await panelHarness(([command, id]) => {
    if (command === "list") return { scopes: [a, b] };
    if (command === "logs") return { text: raw, truncated: false, source: "managed" };
    return id === b.scope_id ? b : a;
  });
  const { cleanLog } = await loadView({ spaces: () => [] });
  assert.equal(cleanLog(raw), logPrefix + special);
  const panel = harness.newPanel();
  panel.click("all");
  await harness.drain();
  panel.click(`scope-${a.scope_id}`);
  await harness.drain();
  assert.ok(panel.text().includes(logPrefix + special));
  assert.doesNotMatch(panel.text(), /\x1b/);
  assert.doesNotMatch(panel.text(), /複製/);

  const textViews = () => panel.render().filter((node) => Object.hasOwn(node, "html"));
  const fields = textViews();
  assert.deepEqual(fields.map((node) => node.html), [
    "<textarea>Scope：scope-a</textarea>",
    `<textarea>就緒原因：${escaped}</textarea>`,
    `<textarea>工作目錄：/project/a/${escaped}</textarea>`,
    "<textarea>根程序 PID：4242</textarea>",
    `<textarea>命令引數：[&quot;run&quot;,&quot;${escaped.replaceAll("&quot;", "\\&quot;")}&quot;]</textarea>`,
    `<textarea>\n${logPrefix}${escaped}</textarea>`,
  ]);
  assert.ok(fields.every((node) => node.isSelectable === true));
  const ids = fields.map((node) => node.identifier);
  assert.equal(new Set(ids).size, fields.length);
  assert.deepEqual(textViews().map((node) => node.identifier), ids);

  panel.click("back");
  panel.click(`scope-${b.scope_id}`);
  await harness.drain();
  const nextFields = textViews();
  assert.equal(nextFields.length, fields.length);
  assert.ok(nextFields.some((node) => node.html === "<textarea>Scope：scope-b</textarea>"));
  assert.ok(nextFields.every((node) => !ids.includes(node.identifier)));
});

test("取消停止、外部服務與清單重新排序均不會改停同名 scope", async () => {
  const a = service("scope-a", "/project/a");
  const b = service("scope-b", "/project/b");
  const external = service("scope-external", "/project/b", { ownership: "OBSERVED", stoppable: false });
  const scopes = [a, b, external];
  const harness = await panelHarness(([command, id, option]) => {
    if (command === "list") return { scopes };
    if (command === "logs") return { text: "", truncated: false };
    if (command === "inspect") return scopes.find((scope) => scope.scope_id === id);
    assert.equal(command, "stop");
    assert.equal(id, a.scope_id);
    return stopReply(a, option === "--dry-run");
  });
  const panel = harness.newPanel();
  panel.click("all");
  await harness.drain();
  panel.click(`scope-${external.scope_id}`);
  await harness.drain();
  assert.match(panel.text(), /外部服務（OBSERVED）不可停止/);
  assert.equal(panel.button("preview-stop"), undefined);
  panel.click("back");
  panel.click(`scope-${a.scope_id}`);
  await harness.drain();
  panel.click("preview-stop");
  await harness.drain();
  assert.match(panel.text(), /目標：web · scope-a\n專案：\/project\/a/);
  assert.match(panel.text(), /PID 123：npm run dev/);
  const cancelled = panel.button("confirm-stop");
  panel.click("cancel-stop");
  cancelled(null, harness.cx);
  assert.deepEqual(harness.calls.filter(([command]) => command === "stop"), [
    ["stop", "scope-a", "--dry-run", "--json"],
  ]);
  panel.click("preview-stop");
  await harness.drain();
  scopes.reverse();
  panel.click("refresh");
  await harness.drain();
  panel.click("confirm-stop");
  await harness.drain();
  assert.match(panel.text(), /已停止服務/);
  assert.deepEqual(harness.calls.filter(([command]) => command === "stop"), [
    ["stop", "scope-a", "--dry-run", "--json"], ["stop", "scope-a", "--dry-run", "--json"],
    ["stop", "scope-a", "--json"],
  ]);
});

test("延遲停止回覆不污染其他目標，連點與跨窗格查詢不會重送或回填舊快取", async () => {
  const a = service("scope-a", "/project/a");
  const b = service("scope-b", "/project/b");
  const stop = Promise.withResolvers();
  const oldList = Promise.withResolvers();
  let holdList = false;
  let running = true;
  const harness = await panelHarness(async ([command, id, option], { cwd }) => {
    if (command === "list") {
      const result = { scopes: [a, b].filter((scope) =>
        (running || scope !== a) && (!cwd || scope.service_key.project === cwd)) };
      if (holdList) {
        holdList = false;
        await oldList.promise;
      }
      return result;
    }
    if (command === "logs") return { text: "", truncated: false };
    if (command === "inspect") return id === a.scope_id ? a : b;
    assert.equal(id, a.scope_id);
    if (option === "--dry-run") return stopReply(a, true);
    await stop.promise;
    running = false;
    return stopReply(a, false);
  });
  const panel = harness.newPanel();
  const other = harness.newPanel();
  panel.render();
  other.click("all");
  await harness.drain();
  assert.ok(other.button("scope-scope-a"));
  panel.click("scope-scope-a");
  await harness.drain();
  const preview = panel.button("preview-stop");
  preview(null, harness.cx);
  preview(null, harness.cx);
  await harness.drain();
  const confirm = panel.button("confirm-stop");
  holdList = true;
  other.click("refresh");
  confirm(null, harness.cx);
  confirm(null, harness.cx);
  harness.setProject("/project/b");
  panel.render();
  panel.view.close();
  stop.resolve();
  oldList.resolve();
  await harness.drain();
  assert.equal(panel.view.selection, null);
  assert.ok(!other.button("scope-scope-a"));
  assert.ok(other.button("scope-scope-b"));
  const reopened = harness.newPanel();
  reopened.click("all");
  await harness.drain();
  assert.ok(!reopened.button("scope-scope-a"));
  assert.deepEqual(harness.calls.filter(([command]) => command === "stop"), [
    ["stop", "scope-a", "--dry-run", "--json"], ["stop", "scope-a", "--json"],
  ]);
});

test("停止結果區分 daemon 拒絕、清理失敗與逾時待確認", async () => {
  const a = service("scope-a", "/project/a");
  const outcomes = [
    [() => ({
      code: 1, body: stopReply(a, false, {
        error: { code: "IDENTITY_UNVERIFIED", message: "程序身分改變" }, cleanup: { attempts: 0 },
      }),
    }), /停止遭拒：程序身分改變/],
    [() => ({
      code: 1, body: stopReply(a, false, {
        error: { code: "CLEANUP_INCOMPLETE", message: "仍有程序" }, cleanup: { attempts: 1, complete: false },
      }),
    }), /停止失敗：仍有程序/],
    [() => { throw new Error("exec timed out"); }, /停止結果待確認/],
  ];
  for (const [response, expected] of outcomes) {
    const harness = await panelHarness(([command, _id, option], { timeout }) => {
      if (command === "list") return { scopes: [a] };
      if (command === "logs") return { text: "", truncated: false };
      if (command === "inspect") return a;
      assert.ok(timeout > 30000);
      if (option === "--dry-run") return stopReply(a, true);
      return response();
    });
    const panel = harness.newPanel();
    panel.render();
    await harness.drain();
    panel.click("scope-scope-a");
    await harness.drain();
    panel.click("preview-stop");
    await harness.drain();
    panel.click("confirm-stop");
    await harness.drain();
    assert.match(panel.text(), expected);
    assert.equal(harness.calls.filter(([command, , flag]) => command === "stop" && flag === "--json").length, 1);
    assert.ok(harness.calls.some(([command, id, , flag]) => command === "inspect" && id === "scope-a" && flag === "--refresh"));
  }
});

test("延遲啟動或預覽回覆不會在切換專案後改選舊 scope", async () => {
  const a = service("scope-a", "/project/a");
  const b = service("scope-b", "/project/b");
  const start = Promise.withResolvers();
  const preview = Promise.withResolvers();
  const harness = await panelHarness(async ([command, id], { cwd }) => {
    if (command === "list") return { scopes: [cwd === a.cwd ? a : b] };
    if (command === "inspect") return id === a.scope_id ? a : b;
    if (command === "logs") return { text: "", truncated: false };
    if (command === "ensure") {
      await start.promise;
      return { ...a, service_key: { ...a.service_key, service_name: id }, result: "STARTED" };
    }
    assert.equal(command, "stop");
    await preview.promise;
    return stopReply(a, true);
  });
  const panel = harness.newPanel();
  panel.render();
  await harness.drain();
  panel.render().find((node) => Object.hasOwn(node, "input")).input.set_value("npm run dev");
  const submit = panel.button("start-service");
  submit(null, harness.cx);
  submit(null, harness.cx);
  harness.setProject(b.cwd);
  panel.render();
  start.resolve();
  await harness.drain();
  assert.ok(panel.button("scope-scope-b"));
  assert.doesNotMatch(panel.text(), /已啟動/);
  assert.equal(harness.calls.filter(([command]) => command === "ensure").length, 1);

  harness.setProject(a.cwd);
  panel.render();
  await harness.drain();
  panel.click("scope-scope-a");
  await harness.drain();
  panel.click("preview-stop");
  harness.setProject(b.cwd);
  panel.render();
  preview.resolve();
  await harness.drain();
  panel.click("scope-scope-b");
  await harness.drain();
  assert.match(panel.text(), /Scope：scope-b/);
  assert.equal(panel.button("confirm-stop"), undefined);
  assert.deepEqual(harness.calls.filter(([command]) => command === "stop"), [
    ["stop", "scope-a", "--dry-run", "--json"],
  ]);
});
