const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

function handler(response) {
  const source = fs.readFileSync(require.resolve('./app.js'), 'utf8');
  const start = source.indexOf('async function handleSwitch(');
  const end = source.indexOf('\nasync function handleCancelSwitch()', start);
  const calls = [];
  const toasts = [];
  const context = vm.createContext({
    profiles: [{ id: 'profile-1', name: 'New profile' }],
    isSwitchingProfile: false,
    progressUnlisten: null,
    $: () => ({}),
    t: (key, args) => `${key}:${JSON.stringify(args || {})}`,
    invoke: async (command) => { calls.push(command); return response(); },
    listen: async () => () => calls.push('unlisten'),
    waitForNextPaint: async () => {},
    showSwitchOverlay: () => {},
    updateSwitchProgress: () => {},
    completeSwitchOverlay: () => {},
    hideSwitchOverlay: () => calls.push('hide'),
    showToast: (text, type) => toasts.push([text, type]),
    loadProfiles: async () => calls.push('profiles'),
    loadStatus: async () => calls.push('status'),
    setTimeout: (callback) => callback(),
  });
  vm.runInContext(source.slice(start, end), context);
  return { run: () => context.handleSwitch('profile-1'), context, calls, toasts };
}

test('后端回滚失败切换后，界面显示恢复结果且不重复发起恢复', async () => {
  const h = handler(() => ({ success: false, rolledBack: true, cancelled: false, errors: ['read only'] }));
  await h.run();
  assert.equal(h.calls.filter((command) => command === 'switch_profile').length, 1);
  assert.equal(h.calls.includes('restore_config'), false);
  assert.ok(h.toasts.some(([text, type]) => text.includes('switchRolledBack') && text.includes('read only') && type === 'error'));
  assert.equal(h.context.isSwitchingProfile, false);
  assert.ok(h.calls.includes('profiles') && h.calls.includes('status') && h.calls.includes('unlisten'));
});

test('取消切换时只在后端已成功恢复后提示已恢复', async () => {
  for (const rolledBack of [true, false]) {
    const h = handler(() => ({ success: false, cancelled: true, rolledBack, errors: ['rollback error'] }));
    await h.run();
    assert.ok(h.toasts[0][0].includes(rolledBack ? 'cancelledRestored' : 'cancelRestoreFailed'));
    assert.equal(h.calls.includes('restore_config'), false);
  }
});

test('切换异常会显示后端错误、清理进度并刷新实际状态', async () => {
  const h = handler(() => { throw new Error('restore failed'); });
  await h.run();
  assert.ok(h.toasts.some(([text, type]) => text.includes('restore failed') && type === 'error'));
  assert.equal(h.context.isSwitchingProfile, false);
  assert.ok(h.calls.includes('hide') && h.calls.includes('profiles') && h.calls.includes('status'));
});

test('账号登录按钮可以双向切换，并在每次成功后刷新状态', async () => {
  const source = fs.readFileSync(require.resolve('./app.js'), 'utf8');
  const start = source.indexOf('async function handleClaudeLoginMode()');
  const end = source.indexOf('\nasync function handleSwitch(', start);
  const button = {};
  const events = [];
  let accountLogin = false;
  const context = vm.createContext({
    $: () => button,
    lastClaudeStatus: { accountLogin },
    isSwitchingProfile: false,
    setButtonBusy: (node, busy) => { node.disabled = busy; },
    updateClaudeLoginButton: () => events.push('label'),
    invoke: async (command, args) => {
      assert.equal(command, 'set_claude_account_login');
      accountLogin = args.accountLogin;
      events.push(accountLogin);
    },
    showToast: (message, type) => events.push(type, message),
    t: (key) => key,
    loadProfiles: async () => events.push('profiles'),
    loadStatus: async () => {
      context.lastClaudeStatus = { accountLogin };
      events.push('status');
    },
  });
  vm.runInContext(source.slice(start, end), context);
  await context.handleClaudeLoginMode();
  await context.handleClaudeLoginMode();
  assert.deepEqual(events, [
    true, 'success', 'claudeAccountLoginStarted', 'profiles', 'status', 'label',
    false, 'success', 'claudeApiRestored', 'profiles', 'status', 'label',
  ]);
  assert.equal(button.disabled, false);
});

test('登录终端启动失败时显示错误，并刷新已经切换成功的账号模式', async () => {
  const source = fs.readFileSync(require.resolve('./app.js'), 'utf8');
  const start = source.indexOf('async function handleClaudeLoginMode()');
  const end = source.indexOf('\nasync function handleSwitch(', start);
  const button = {};
  const toasts = [];
  let savedAccountLogin = false;
  let profilesRefreshed = false;
  const context = vm.createContext({
    $: () => button,
    lastClaudeStatus: { accountLogin: false },
    isSwitchingProfile: false,
    setButtonBusy: (node, busy) => { node.disabled = busy; },
    updateClaudeLoginButton: () => { button.accountLogin = context.lastClaudeStatus.accountLogin; },
    invoke: async () => {
      savedAccountLogin = true;
      throw new Error('已切换为账号登录，但打开登录终端失败');
    },
    showToast: (message, type) => toasts.push([message, type]),
    t: (key) => key,
    loadProfiles: async () => { profilesRefreshed = true; },
    loadStatus: async () => { context.lastClaudeStatus = { accountLogin: savedAccountLogin }; },
  });
  vm.runInContext(source.slice(start, end), context);
  await context.handleClaudeLoginMode();
  assert.equal(toasts.length, 1);
  assert.match(toasts[0][0], /打开登录终端失败/);
  assert.equal(toasts[0][1], 'error');
  assert.equal(profilesRefreshed, true);
  assert.equal(button.accountLogin, true);
  assert.equal(button.disabled, false);
  assert.equal(context.isSwitchingProfile, false);
});
