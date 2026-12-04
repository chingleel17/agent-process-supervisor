// 先執行 cargo build --workspace，再執行：
// node --experimental-vm-modules --test scripts/test-herdr-app-service-mod.mjs
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { test } from "node:test";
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
        return node;
      };
    },
  });
  return node;
}

function descendants(node) {
  return typeof node === "string" ? [node] : [node, ...node.nodes.flatMap(descendants)];
}

async function loadView(herdr) {
  const exports = {
    "gpui-kit": { div: element, View: class {} },
    "gpui-base": { h_flex: element, v_flex: element },
    herdr: {
      checking: () => false, theme: () => ({}),
      panes: () => [], props: () => null, exec() {}, run() {}, closeOverlay() {}, ...herdr,
    },
  };
  const module = new SourceTextModule(mod);
  await module.link((name) => new SyntheticModule(Object.keys(exports[name]), function () {
    for (const [key, value] of Object.entries(exports[name])) this.setExport(key, value);
  }));
  await module.evaluate();
  return (props, ctx) => {
    const view = new module.namespace.default();
    view.init(props, ctx);
    return view;
  };
}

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
  assert.equal(projectView.split(a).length, 2);
  assert.doesNotMatch(projectView, /nested|執行網域：local/);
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
  assert.match(output(), /same-name\nRUNNING/);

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
