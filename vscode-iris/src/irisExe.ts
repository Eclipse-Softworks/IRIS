import * as vscode from 'vscode';
import * as child_process from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const IS_WIN = process.platform === 'win32';
const EXE_NAME = IS_WIN ? 'iris.exe' : 'iris';

export interface ProbeResult {
    ok: boolean;
    /** First line of `--version` on success, or a human-readable reason. */
    detail: string;
    /** Full stdout from `--version` when available. */
    fullOutput?: string;
    /** Raw exit status when the process launched but failed. */
    status?: number | null;
}

let resolved: string | undefined;
let resolvedForConfig: string | undefined;
let lastProbe: ProbeResult | undefined;
let fallbackNotice: string | undefined;

const probeCache = new Map<string, { mtimeMs: number; result: ProbeResult }>();

function cacheKey(exe: string): string {
    if (exe === EXE_NAME) {
        return EXE_NAME;
    }
    const normalized = path.normalize(path.resolve(exe));
    return IS_WIN ? normalized.toLowerCase() : normalized;
}

function getUserHome(): string {
    return process.env.USERPROFILE || process.env.HOME || os.homedir() || '';
}

/** Expand leading `~`, `%VAR%`, and `$VAR` / `${VAR}` references and trim quotes. */
export function expandPathVars(raw: string): string {
    let value = raw.trim();
    if (
        (value.startsWith('"') && value.endsWith('"') && value.length >= 2) ||
        (value.startsWith("'") && value.endsWith("'") && value.length >= 2)
    ) {
        value = value.slice(1, -1).trim();
    }
    if (!value) {
        return '';
    }

    const home = getUserHome();
    if (home) {
        if (value === '~') {
            value = home;
        } else if (value.startsWith('~/') || value.startsWith('~\\')) {
            value = path.join(home, value.slice(2));
        }
    }

    // Windows `%VAR%` expansion.
    value = value.replace(/%([^%]+)%/g, (full, name: string) => {
        const hit = process.env[name];
        return hit !== undefined ? hit : full;
    });

    // POSIX `$VAR` / `${VAR}` expansion.
    value = value.replace(/\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)/g, (full, braced?: string, plain?: string) => {
        const name = braced ?? plain ?? '';
        const hit = process.env[name];
        return hit !== undefined ? hit : full;
    });

    return value.trim();
}

function isFile(filePath: string): boolean {
    try {
        return fs.statSync(filePath).isFile();
    } catch {
        return false;
    }
}

function isDir(dirPath: string): boolean {
    try {
        return fs.statSync(dirPath).isDirectory();
    } catch {
        return false;
    }
}

function mtimeMs(file: string): number {
    try {
        const st = fs.statSync(file);
        return st.isFile() ? st.mtimeMs : -1;
    } catch {
        return -1;
    }
}

function hasPathSeparator(p: string): boolean {
    return p.includes('/') || p.includes('\\');
}

/**
 * Normalize an explicit `iris.executablePath` setting.
 *
 * Returns `undefined` when auto-detection should run (`""`, `"auto"`, `"iris"`,
 * or `"iris.exe"`). If the configured value points to a directory (for example
 * `"~/.iris/bin/"`), resolves `<dir>/iris(.exe)` or `<dir>/bin/iris(.exe)`.
 */
export function resolveConfiguredPath(raw: string): string | undefined {
    const trimmed = raw.trim();
    if (!trimmed) {
        return undefined;
    }
    const lower = trimmed.toLowerCase();
    if (lower === 'auto' || lower === 'iris' || lower === EXE_NAME.toLowerCase()) {
        return undefined;
    }

    const expanded = expandPathVars(trimmed);
    if (!expanded) {
        return undefined;
    }
    const expandedLower = expanded.toLowerCase();
    if (expandedLower === 'auto' || expandedLower === 'iris' || expandedLower === EXE_NAME.toLowerCase()) {
        return undefined;
    }

    const trailingSep = expanded.endsWith('/') || expanded.endsWith('\\');
    if (trailingSep || isDir(expanded)) {
        const direct = path.join(expanded, EXE_NAME);
        if (isFile(direct)) {
            return direct;
        }
        const inBin = path.join(expanded, 'bin', EXE_NAME);
        if (isFile(inBin)) {
            return inBin;
        }
        return direct;
    }

    return expanded;
}

/**
 * Whether this binary can actually launch.
 *
 * Caches by normalized path + `mtimeMs` so startup preflight, status bar
 * version badges, and restarts never spawn `--version` repeatedly for the
 * same unchanged binary.
 */
export function probeIrisExe(exe: string): ProbeResult {
    const key = cacheKey(exe);
    const stamp = exe === EXE_NAME ? -1 : mtimeMs(exe);
    const cached = probeCache.get(key);
    if (cached && cached.mtimeMs === stamp) {
        return cached.result;
    }

    let result: ProbeResult;
    try {
        const out = child_process.execFileSync(exe, ['--version'], {
            encoding: 'utf8',
            timeout: 8000,
            windowsHide: true,
        });
        const first = out.split(/\r?\n/)[0].trim();
        result = { ok: true, detail: first || 'launched', fullOutput: out };
    } catch (err: any) {
        result = { ok: false, detail: describeLaunchFailure(err), status: err?.status ?? null };
    }

    probeCache.set(key, { mtimeMs: stamp, result });
    return result;
}

/** Turn a failed spawn into something a user can act on. */
function describeLaunchFailure(err: any): string {
    if (err?.code === 'ENOENT') {
        return 'not found';
    }
    if (err?.code === 'EACCES' || err?.code === 'EISDIR') {
        return `not an executable file (${err.code})`;
    }
    if (err?.code === 'ETIMEDOUT') {
        return 'timed out running --version';
    }
    // Windows surfaces loader failures as NTSTATUS values in the exit code.
    const status: number | null | undefined = err?.status;
    if (typeof status === 'number') {
        const unsigned = status < 0 ? status + 0x100000000 : status;
        switch (unsigned) {
            case 0xc0000135:
                return 'missing DLL (STATUS_DLL_NOT_FOUND 0xC0000135) — the binary cannot load; '
                    + 'it is most likely a stale install that still imports the ML runtime DLLs';
            case 0xc0000139:
                return 'missing DLL entry point (STATUS_ENTRYPOINT_NOT_FOUND 0xC0000139)';
            case 0xc000007b:
                return 'architecture mismatch (STATUS_INVALID_IMAGE_FORMAT 0xC000007B) — 32/64-bit mix';
            case 0xc0000005:
                return 'crashed on start (STATUS_ACCESS_VIOLATION 0xC0000005)';
            default:
                return `exited with status 0x${unsigned.toString(16).toUpperCase()}`;
        }
    }
    return String(err?.message ?? err);
}

/** A workspace's `target/release` and `target/debug` binaries, newest first. */
export function workspaceBuilds(root: string): string[] {
    return [
        path.join(root, 'target', 'release', EXE_NAME),
        path.join(root, 'target', 'debug', EXE_NAME),
    ].sort((a, b) => mtimeMs(b) - mtimeMs(a));
}

function isCompilerRoot(dir: string): boolean {
    if (isFile(path.join(dir, 'target', 'release', EXE_NAME)) || isFile(path.join(dir, 'target', 'debug', EXE_NAME))) {
        return true;
    }
    return isFile(path.join(dir, 'Cargo.toml')) && isFile(path.join(dir, 'src', 'main.rs'));
}

/**
 * Walk upward from open workspace folders and the active editor file to find
 * IRIS compiler repository roots even when a subfolder (e.g. `projects/...`)
 * was opened directly.
 */
export function findCompilerWorkspaceRoots(): string[] {
    const seeds: string[] = [];
    for (const folder of vscode.workspace.workspaceFolders ?? []) {
        seeds.push(folder.uri.fsPath);
    }
    const activeUri = vscode.window.activeTextEditor?.document.uri;
    if (activeUri && activeUri.scheme === 'file') {
        seeds.push(path.dirname(activeUri.fsPath));
    }

    const roots: string[] = [];
    const seen = new Set<string>();
    for (const seed of seeds) {
        let dir = path.resolve(seed);
        while (true) {
            const key = IS_WIN ? dir.toLowerCase() : dir;
            if (!seen.has(key)) {
                seen.add(key);
                if (isCompilerRoot(dir)) {
                    roots.push(dir);
                }
            }
            const parent = path.dirname(dir);
            if (parent === dir) {
                break;
            }
            dir = parent;
        }
    }
    return roots;
}

/** All `target/{release,debug}/iris(.exe)` candidates across compiler roots, newest first. */
export function allWorkspaceBuilds(): string[] {
    const builds: string[] = [];
    const seen = new Set<string>();
    for (const root of findCompilerWorkspaceRoots()) {
        for (const build of workspaceBuilds(root)) {
            const key = IS_WIN ? path.resolve(build).toLowerCase() : path.resolve(build);
            if (!seen.has(key)) {
                seen.add(key);
                builds.push(build);
            }
        }
    }
    return builds.sort((a, b) => mtimeMs(b) - mtimeMs(a));
}

function scanSystemPath(): string[] {
    const rawPath = process.env.PATH || process.env.Path || '';
    if (!rawPath) {
        return [];
    }
    const out: string[] = [];
    for (const entry of rawPath.split(path.delimiter)) {
        const dir = expandPathVars(entry);
        if (!dir) {
            continue;
        }
        const candidate = path.join(dir, EXE_NAME);
        if (isFile(candidate)) {
            out.push(candidate);
        }
    }
    return out;
}

/**
 * Candidate binaries, best first.
 *
 * A workspace build is preferred when working inside or under the compiler
 * repository, followed by `IRIS_HOME`, `~/.iris/bin`, `~/.cargo/bin`, standard
 * OS install directories, explicit `PATH` matches, and bare `iris` as fallback.
 */
function candidatePaths(): string[] {
    const raw: string[] = [];

    raw.push(...allWorkspaceBuilds());

    const irisHome = process.env.IRIS_HOME ? expandPathVars(process.env.IRIS_HOME) : '';
    if (irisHome) {
        raw.push(path.join(irisHome, 'bin', EXE_NAME));
        raw.push(path.join(irisHome, EXE_NAME));
    }

    const home = getUserHome();
    if (home) {
        raw.push(path.join(home, '.iris', 'bin', EXE_NAME));
        raw.push(path.join(home, '.cargo', 'bin', EXE_NAME));
        if (!IS_WIN) {
            raw.push(path.join(home, '.local', 'bin', EXE_NAME));
        }
    }

    if (IS_WIN) {
        const localAppData = process.env.LOCALAPPDATA;
        if (localAppData) {
            raw.push(path.join(localAppData, 'Programs', 'IRIS', 'bin', EXE_NAME));
            raw.push(path.join(localAppData, 'IRIS', 'bin', EXE_NAME));
        }
        const programFiles = process.env.ProgramFiles || 'C:\\Program Files';
        raw.push(path.join(programFiles, 'IRIS', 'bin', EXE_NAME));
        raw.push(path.join(programFiles, 'IRIS', EXE_NAME));
        raw.push('C:\\Program Files\\IRIS\\bin\\iris.exe');
        raw.push('C:\\Program Files\\IRIS\\iris.exe');
        raw.push('C:\\IRIS\\bin\\iris.exe');
    } else {
        raw.push('/opt/homebrew/bin/iris');
        raw.push('/usr/local/bin/iris');
        raw.push('/usr/bin/iris');
    }

    raw.push(...scanSystemPath());
    raw.push(EXE_NAME);

    const out: string[] = [];
    const seen = new Set<string>();
    for (const candidate of raw) {
        const isBare = candidate === EXE_NAME;
        const normalized = isBare ? EXE_NAME : path.normalize(candidate);
        const key = IS_WIN ? normalized.toLowerCase() : normalized;
        if (!seen.has(key)) {
            seen.add(key);
            out.push(normalized);
        }
    }
    return out;
}

/** Whether `exe` is a compiler built in the workspace or an ancestor repository `target/`. */
export function isWorkspaceBuild(exe: string): boolean {
    if (!hasPathSeparator(exe)) {
        return false;
    }
    const resolvedExe = IS_WIN ? path.resolve(exe).toLowerCase() : path.resolve(exe);
    if (
        allWorkspaceBuilds().some(b => {
            const key = IS_WIN ? path.resolve(b).toLowerCase() : path.resolve(b);
            return key === resolvedExe;
        })
    ) {
        return true;
    }
    const debugSuffix = path.join('target', 'debug', EXE_NAME);
    const releaseSuffix = path.join('target', 'release', EXE_NAME);
    const normSuffixDebug = IS_WIN ? debugSuffix.toLowerCase() : debugSuffix;
    const normSuffixRelease = IS_WIN ? releaseSuffix.toLowerCase() : releaseSuffix;
    return resolvedExe.endsWith(path.sep + normSuffixDebug) || resolvedExe.endsWith(path.sep + normSuffixRelease);
}

/**
 * The binary to run as the language server for `exe`.
 *
 * A workspace build runs from a copy in the temp directory. Windows will not
 * replace an executable that is running, so serving from `target/` itself
 * made every `cargo build` fail with "Access is denied" while the editor was
 * open. The copy is named by the build's timestamp; older copies are removed
 * when they are no longer in use.
 */
export function serverBinaryFor(exe: string): string {
    if (!isWorkspaceBuild(exe)) {
        return exe;
    }
    const dir = path.join(os.tmpdir(), 'iris-lsp');
    const stamp = Math.floor(mtimeMs(exe));
    const copy = path.join(dir, `iris-${stamp}${IS_WIN ? '.exe' : ''}`);
    try {
        fs.mkdirSync(dir, { recursive: true });
        if (!fs.existsSync(copy)) {
            fs.copyFileSync(exe, copy);
            if (!IS_WIN) {
                fs.chmodSync(copy, 0o755);
            }
        }
        for (const old of fs.readdirSync(dir)) {
            const full = path.join(dir, old);
            if (full !== copy) {
                try { fs.unlinkSync(full); } catch { /* still running */ }
            }
        }
        return copy;
    } catch {
        return exe;
    }
}

function autoDetectCandidate(): { path: string; probe?: ProbeResult } {
    const candidates = candidatePaths();
    let firstExisting: string | undefined;

    for (const candidate of candidates) {
        const bare = candidate === EXE_NAME;
        if (!bare && !isFile(candidate)) {
            continue;
        }
        if (!firstExisting) {
            firstExisting = candidate;
        }
        const probe = probeIrisExe(candidate);
        if (probe.ok) {
            return { path: candidate, probe };
        }
        lastProbe = probe;
    }

    return { path: firstExisting ?? EXE_NAME, probe: lastProbe };
}

/**
 * Resolve the iris executable, preferring one that actually runs.
 *
 * An explicit `iris.executablePath` is honored when valid (including expanding
 * env vars/`~` and resolving a directory path such as `~/.iris/bin/` to
 * `~/.iris/bin/iris.exe`). If an explicit path cannot launch, auto-detection
 * finds a working compiler automatically and logs a one-time notice instead of
 * trapping the language server in crash loops.
 */
export function getIrisExe(): string {
    const rawConfigured = vscode.workspace
        .getConfiguration('iris')
        .get<string>('executablePath', '')
        .trim();
    const configuredTarget = resolveConfiguredPath(rawConfigured);
    const configKey = configuredTarget ?? '__auto__';

    if (
        resolved &&
        resolvedForConfig === configKey &&
        (resolved === EXE_NAME || isFile(resolved))
    ) {
        return resolved;
    }

    resolvedForConfig = configKey;
    fallbackNotice = undefined;

    if (configuredTarget) {
        const existsOrCommand = isFile(configuredTarget) || !hasPathSeparator(configuredTarget);
        const probe = existsOrCommand
            ? probeIrisExe(configuredTarget)
            : ({ ok: false, detail: 'not found' } as ProbeResult);
        if (probe.ok) {
            resolved = configuredTarget;
            lastProbe = probe;
            return configuredTarget;
        }

        const auto = autoDetectCandidate();
        if (auto.probe?.ok) {
            fallbackNotice = `Configured iris.executablePath '${rawConfigured}' could not launch (${probe.detail}); using auto-detected '${auto.path}' instead.`;
            resolved = auto.path;
            lastProbe = auto.probe;
            return auto.path;
        }

        resolved = configuredTarget;
        lastProbe = probe;
        return configuredTarget;
    }

    const auto = autoDetectCandidate();
    resolved = auto.path;
    lastProbe = auto.probe;
    return auto.path;
}

/** Pop any one-shot fallback notice recorded when an invalid setting was overridden. */
export function consumeFallbackNotice(): string | undefined {
    const msg = fallbackNotice;
    fallbackNotice = undefined;
    return msg;
}

/** The probe result for the most recently considered candidate, if any. */
export function getLastProbe(): ProbeResult | undefined {
    return lastProbe;
}

/** Re-run resolution — call after settings change or an explicit restart. */
export function resetIrisExeCache(): void {
    resolved = undefined;
    resolvedForConfig = undefined;
    lastProbe = undefined;
    fallbackNotice = undefined;
    probeCache.clear();
}

/** Whether no compiler is there at all, in contrast to one that does not start. */
export function noCompilerFound(): boolean {
    return !candidatePaths().some(candidate => candidate !== EXE_NAME && isFile(candidate))
        && !probeIrisExe(EXE_NAME).ok;
}

/** Every candidate with its probe outcome, for diagnostics output. */
export function diagnoseCandidates(): string[] {
    const lines: string[] = [];
    for (const candidate of candidatePaths()) {
        const bare = candidate === EXE_NAME;
        if (!bare && !isFile(candidate)) {
            lines.push(`  [absent ] ${candidate}`);
            continue;
        }
        const probe = probeIrisExe(candidate);
        lines.push(`  [${probe.ok ? 'OK     ' : 'BROKEN '}] ${candidate} — ${probe.detail}`);
    }
    return lines;
}

function describeSource(candidate: string): string {
    if (isWorkspaceBuild(candidate)) {
        return 'Workspace build';
    }
    const lower = candidate.toLowerCase();
    if (lower.includes(`${path.sep}.iris${path.sep}`.toLowerCase())) {
        return 'User IRIS install (~/.iris/bin)';
    }
    if (lower.includes(`${path.sep}.cargo${path.sep}`.toLowerCase())) {
        return 'Cargo install (~/.cargo/bin)';
    }
    return 'Detected on system';
}

/**
 * Interactive picker for selecting or resetting to auto-detection for `iris.executablePath`.
 * Returns `true` if configuration changed.
 */
export async function selectIrisExecutable(): Promise<boolean> {
    interface ExePickItem extends vscode.QuickPickItem {
        action: 'auto' | 'path' | 'browse';
        exePath?: string;
    }

    const items: ExePickItem[] = [
        {
            label: '$(sparkle) Automatic Detection (Recommended)',
            description: 'Use newest workspace target/{release,debug}, IRIS_HOME, ~/.iris/bin, ~/.cargo/bin, or PATH',
            action: 'auto',
        },
    ];

    for (const candidate of candidatePaths()) {
        if (candidate === EXE_NAME || !isFile(candidate)) {
            continue;
        }
        const probe = probeIrisExe(candidate);
        if (!probe.ok) {
            continue;
        }
        items.push({
            label: `$(check) ${probe.detail}`,
            description: describeSource(candidate),
            detail: candidate,
            action: 'path',
            exePath: candidate,
        });
    }

    items.push({
        label: '$(folder-opened) Browse for iris executable...',
        description: `Locate ${EXE_NAME} manually`,
        action: 'browse',
    });

    const pick = await vscode.window.showQuickPick(items, {
        title: 'IRIS: Select / Auto-Detect Compiler Executable',
        placeHolder: 'Choose which iris compiler executable the extension should use',
    });
    if (!pick) {
        return false;
    }

    const cfg = vscode.workspace.getConfiguration('iris');
    const target = vscode.workspace.workspaceFolders?.length
        ? vscode.ConfigurationTarget.Workspace
        : vscode.ConfigurationTarget.Global;

    if (pick.action === 'auto') {
        // Workspace auto-detection must preserve the user's global override.
        await cfg.update('executablePath', target === vscode.ConfigurationTarget.Workspace ? 'auto' : undefined, target);
        resetIrisExeCache();
        const chosen = getIrisExe();
        vscode.window.showInformationMessage(`IRIS: Auto-detected compiler '${chosen}'.`);
        return true;
    }

    let nextPath = pick.exePath;
    if (pick.action === 'browse') {
        const uris = await vscode.window.showOpenDialog({
            canSelectFiles: true,
            canSelectFolders: false,
            canSelectMany: false,
            title: `Select ${EXE_NAME}`,
            filters: IS_WIN ? { 'IRIS Executable': ['exe'] } : undefined,
        });
        if (!uris || uris.length === 0) {
            return false;
        }
        nextPath = uris[0].fsPath;
    }

    if (!nextPath) {
        return false;
    }
    await cfg.update('executablePath', nextPath, target);
    resetIrisExeCache();
    vscode.window.showInformationMessage(`IRIS: Compiler executable set to '${nextPath}'.`);
    return true;
}
