/** Replace comments and quoted literals with spaces while preserving offsets. */
function codeOnly(source: string): string {
    // split('') intentionally keeps UTF-16 code units so RegExp indices match
    // VS Code's TextDocument.positionAt offsets even before non-BMP text.
    const chars = source.split('');
    let i = 0;
    while (i < chars.length) {
        if (chars[i] === '/' && chars[i + 1] === '/') {
            while (i < chars.length && chars[i] !== '\n') {
                chars[i++] = ' ';
            }
        } else if (chars[i] === '/' && chars[i + 1] === '*') {
            let depth = 0;
            while (i < chars.length) {
                if (chars[i] === '/' && chars[i + 1] === '*') {
                    chars[i++] = ' ';
                    chars[i++] = ' ';
                    depth++;
                } else if (chars[i] === '*' && chars[i + 1] === '/') {
                    chars[i++] = ' ';
                    chars[i++] = ' ';
                    depth--;
                    if (depth === 0) { break; }
                } else {
                    if (chars[i] !== '\n') { chars[i] = ' '; }
                    i++;
                }
            }
        } else if (chars[i] === 'r' && chars[i + 1] === '"') {
            // Raw strings have no backslash escapes.
            chars[i++] = ' ';
            chars[i++] = ' ';
            while (i < chars.length && chars[i] !== '"') {
                if (chars[i] !== '\n') { chars[i] = ' '; }
                i++;
            }
            if (i < chars.length) { chars[i++] = ' '; }
        } else if (chars[i] === '"' || chars[i] === "'") {
            const quote = chars[i];
            chars[i++] = ' ';
            while (i < chars.length) {
                if (chars[i] === '\\') {
                    chars[i++] = ' ';
                    if (i < chars.length && chars[i] !== '\n') { chars[i] = ' '; }
                    i++;
                } else if (chars[i] === quote) {
                    chars[i++] = ' ';
                    break;
                } else {
                    if (chars[i] !== '\n') { chars[i] = ' '; }
                    i++;
                }
            }
        } else {
            i++;
        }
    }
    return chars.join('');
}

export interface IrisFunction {
    name: string;
    line: number;
    column: number;
    isTest: boolean;
}

/** One scan for CodeLens, the test tree and the function picker. */
export function discoverFunctions(source: string): IrisFunction[] {
    if (!source.includes('def')) { return []; }
    const text = codeOnly(source);
    const definition = /^[ \t]*(?:@\w+(?:\([^)\n]*\))?[ \t]+)*(?:pub[ \t]+)?(?:(?:async|const)[ \t]+)?def\s+([A-Za-z_]\w*)\s*\(\s*\)/gm;
    const functions: IrisFunction[] = [];
    let offset = 0, line = 0, lineStart = 0, depth = 0;
    for (const match of text.matchAll(definition)) {
        const name = match[1];
        const start = match.index! + match[0].lastIndexOf(name);
        while (offset < start) {
            const ch = text[offset++];
            if (ch === '\n') { line++; lineStart = offset; }
            if (ch === '{') { depth++; }
            if (ch === '}') { depth = Math.max(0, depth - 1); }
        }
        if (depth || name.startsWith('__')) { continue; }
        functions.push({ name, line, column: start - lineStart, isTest: name.startsWith('test_') });
    }
    return functions;
}
