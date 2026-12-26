// Launch the installed editor in an isolated profile, without touching the user's settings.
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const win = process.platform === 'win32';
const editor = process.env.VSCODE_EXECUTABLE || (win
    ? path.join(process.env.LOCALAPPDATA, 'Programs', 'Microsoft VS Code', 'Code.exe') : 'code');
const compiler = process.env.IRIS_EXE || path.resolve(root, '..', 'target', 'debug', win ? 'iris.exe' : 'iris');
if (!fs.existsSync(compiler)) { throw new Error('Build iris or set IRIS_EXE to the compiler executable'); }
const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'iris-vscode-'));
const workspace = path.join(profile, 'sample project');
fs.mkdirSync(path.join(workspace, '.vscode'), { recursive: true });
fs.writeFileSync(path.join(workspace, '.vscode', 'settings.json'), JSON.stringify({
    'iris.executablePath': compiler, 'git.enabled': false, 'chat.disableAIFeatures': true, 'debug.openDebug': 'neverOpen', 'debug.focusWindowOnBreak': false,
}));
fs.writeFileSync(path.join(workspace, 'main.iris'), [
    '/* def test_comment() -> i64 { 0 } */',
    'def helper() -> i64 { 5 }',
    'def test_count() -> i64 { 0 }',
    'def main() -> i64 {',
    '    val x = 41;',
    '    print(x);',
    '    0',
    '}', '',
].join('\n'));
const env = { ...process.env };
delete env.ELECTRON_RUN_AS_NODE;
delete env.VSCODE_IPC_HOOK_CLI;
const result = spawnSync(editor, [
    '--user-data-dir=' + path.join(profile, 'user'), '--extensions-dir=' + path.join(profile, 'extensions'),
    '--disable-extensions', '--disable-extension=vscode.git', '--disable-telemetry', '--skip-welcome', '--skip-release-notes',
    '--disable-workspace-trust', '--disable-gpu', '--disable-updates',
    '--extensionDevelopmentPath=' + root, '--extensionTestsPath=' + path.join(__dirname, 'host.cjs'), workspace,
], { env, windowsHide: true, timeout: 90000, stdio: 'inherit' });
if (result.error || result.status !== 0 || !fs.existsSync(path.join(workspace, 'host-passed'))) {
    console.error('Extension host failed. Test profile retained at', profile);
    throw result.error || new Error('Extension test exit ' + result.status);
}
console.log('IRIS extension host passed');
try {
    fs.rmSync(profile, { recursive: true, maxRetries: 5, retryDelay: 200 });
} catch (error) {
    if (!['EPERM', 'EBUSY'].includes(error.code)) { throw error; }
    console.warn('VS Code still holds files in the temporary profile', profile);
}
