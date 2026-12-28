# The IRIS Programming Language

Open [the reader](../The-IRIS-Programming-Language.html) in a browser. Download the file first if your repository viewer displays the HTML source. The book, code highlighting, artwork, fonts and search run offline. The build also writes a PDF, which is not in the repository; the download button needs it beside the HTML. Links to other repository files assume the usual repository layout.

Press `/` or `Ctrl+K` (`⌘K` on macOS) to find a heading, phrase or function. Use the arrow keys and Enter to jump to a result. Press Escape to close search. The copy button omits the line numbers. The wrap control changes the display without changing the code. The **Aa** control cycles through three text sizes.

## Rebuild both editions

Edit [BOOK.md](../BOOK.md). Use the existing part and chapter heading levels and label code fences with `iris`, `sh`, `powershell`, `toml`, `bnf` or `text`. The reader builds its navigation from the headings. Keep the Markdown contents list current for readers on GitHub.

Use Node.js 22 or newer and a local Chrome, Edge or Chromium installation. Set `CHROME_PATH` to the browser executable if it is outside the paths in `browser.mjs`. From the repository root run

```sh
npm ci --prefix docs/book
npm run build --prefix docs/book
npm test --prefix docs/book
```

The build writes both files in `docs/`. It renders the PDF twice to obtain the chapter page numbers and checks that inserting them leaves the destinations unchanged. For an HTML-only build without a browser, run `npm run html --prefix docs/book`.

On Windows, `docs\book\build-pdf.bat` runs the same build after dependency installation. The original Pandoc and XeLaTeX path remains available with `docs\book\build-pdf.bat --latex` or as a fallback without Node dependencies. It produces a different print layout.

## Check examples

The browser tests compare every displayed snippet with its Markdown source. Set `IRIS_BIN` to the absolute compiler path to also run `iris check` on each IRIS fence containing `def main(`. For example, in PowerShell

```powershell
$env:IRIS_BIN = (Resolve-Path target/debug/iris.exe).Path
npm.cmd test --prefix docs/book
```

These checks do not execute the examples. Run changed programs separately with their required dependencies. Some examples use hardware or external services.

## Font licenses

The reader embeds the Latin variable fonts Inter, Source Serif 4 and JetBrains Mono from Fontsource. The build includes their license texts beside the font definitions in the HTML.
