const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

function loadHandler(invoke) {
  const source = fs.readFileSync(require.resolve("./app.js"), "utf8");
  const start = source.indexOf("async function handleCodexAccountLogin()");
  assert.notEqual(start, -1, "账号登录处理函数必须存在");
  const end = source.indexOf("\nasync function ", start + 1);
  const button = { disabled: false };
  const events = [];
  const context = vm.createContext({
    $: () => button,
    currentLang: "zh",
    invoke,
    setButtonBusy: (node, busy) => { node.disabled = busy; events.push(["busy", busy]); },
    showToast: (message, type) => events.push([type, message]),
    loadCodexProfiles: async () => events.push(["profiles"]),
    loadCodexStatus: async () => events.push(["status"]),
    offerCodexThreadMigration: async () => events.push(["migration"]),
  });
  vm.runInContext(source.slice(start, end), context);
  return { run: () => context.handleCodexAccountLogin(), button, events };
}

test("账号登录成功后刷新档案与状态，并提示在 Codex 中登录", async () => {
  const calls = [];
  const handler = loadHandler(async (command) => calls.push(command));
  await handler.run();
  assert.deepEqual(calls, ["switch_codex_to_account_login"]);
  assert.equal(handler.button.disabled, false);
  assert.ok(handler.events.some(([name]) => name === "profiles"));
  assert.ok(handler.events.some(([name]) => name === "status"));
  assert.ok(handler.events.some(([name, text]) => name === "success" && text.includes("Codex") && text.includes("登录")));
});

test("账号登录失败显示错误、恢复按钮且不刷新成功状态", async () => {
  const handler = loadHandler(async () => { throw new Error("配置文件不可写"); });
  await handler.run();
  assert.equal(handler.button.disabled, false);
  assert.ok(handler.events.some(([name, text]) => name === "error" && text.includes("配置文件不可写")));
  assert.equal(handler.events.some(([name]) => name === "success" || name === "profiles"), false);
});

test("账号登录进行中忽略重复点击", async () => {
  let finish;
  let calls = 0;
  const handler = loadHandler(() => { calls++; return new Promise((resolve) => { finish = resolve; }); });
  const pending = handler.run();
  await handler.run();
  assert.equal(calls, 1);
  finish();
  await pending;
});

test("账号登录成功后检查旧对话迁移，失败时不检查", async () => {
  const ok = loadHandler(async () => {});
  await ok.run();
  assert.ok(ok.events.some(([name]) => name === "migration"));
  const failed = loadHandler(async () => { throw new Error("x"); });
  await failed.run();
  assert.equal(failed.events.some(([name]) => name === "migration"), false);
});

function loadMigration({ plan, confirm = true, migrateResult, migrateError, lang = "zh" }) {
  const source = fs.readFileSync(require.resolve("./app.js"), "utf8");
  const start = source.indexOf("async function offerCodexThreadMigration()");
  assert.notEqual(start, -1, "迁移函数必须存在");
  const end = source.indexOf("\nasync function ", start + 1);
  const calls = [];
  const events = [];
  const context = vm.createContext({
    currentLang: lang,
    console: { warn: () => {} },
    invoke: async (command, args) => {
      calls.push([command, args]);
      if (command === "get_codex_thread_migration_plan") return plan;
      if (migrateError) throw new Error(migrateError);
      return migrateResult;
    },
    appConfirm: async (message, options) => { events.push(["confirm", message, options]); return confirm; },
    showToast: (message, type) => events.push([type, message]),
  });
  vm.runInContext(source.slice(start, end), context);
  return { run: () => context.offerCodexThreadMigration(), calls, events };
}

const PLAN = { targetProvider: "custom", fromProviders: { openai: 13 }, threadCount: 13, desktopRunning: false, canRestartDesktop: true };

test("没有需要迁移的对话时什么也不做", async () => {
  const m = loadMigration({ plan: null });
  await m.run();
  assert.deepEqual(m.calls.map(([c]) => c), ["get_codex_thread_migration_plan"]);
  assert.equal(m.events.length, 0);
});

test("桌面版未运行时不打扰用户，直接迁移并提示数量", async () => {
  const m = loadMigration({ plan: PLAN, migrateResult: { threadsMigrated: 13, desktopRestarted: false } });
  await m.run();
  assert.equal(m.calls[1][0], "migrate_codex_threads_to_current");
  assert.equal(m.calls[1][1].restartDesktop, true);
  assert.equal(m.events.some(([name]) => name === "confirm"), false);
  assert.ok(m.events.some(([name, text]) => name === "success" && text.includes("13")));
});

test("桌面版运行中先确认，说明来源与重启影响；取消则不迁移", async () => {
  const m = loadMigration({ plan: { ...PLAN, desktopRunning: true }, confirm: false });
  await m.run();
  const confirm = m.events.find(([name]) => name === "confirm");
  assert.ok(confirm[1].includes("openai × 13") && confirm[1].includes("重启"));
  assert.equal(confirm[2].confirmText, "迁移并重启桌面版");
  assert.equal(m.calls.length, 1);
});

test("无法自动重启的平台提示先手动退出", async () => {
  const m = loadMigration({
    plan: { ...PLAN, desktopRunning: true, canRestartDesktop: false },
    migrateResult: { threadsMigrated: 13, desktopRestarted: false },
  });
  await m.run();
  const confirm = m.events.find(([name]) => name === "confirm");
  assert.ok(confirm[1].includes("完全退出"));
  assert.equal(confirm[2].confirmText, "已退出，开始迁移");
  assert.equal(m.calls[1][0], "migrate_codex_threads_to_current");
});

test("迁移失败显示错误", async () => {
  const m = loadMigration({ plan: PLAN, migrateError: "ChatGPT 桌面版没有退出" });
  await m.run();
  assert.ok(m.events.some(([name, text]) => name === "error" && text.includes("没有退出")));
});
