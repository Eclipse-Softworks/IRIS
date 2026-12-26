#!/usr/bin/env bash
# ──────────────────────────────────────────────────────────────────────────
# build-pkg.sh — Build a macOS .pkg installer for IRIS Language
# ──────────────────────────────────────────────────────────────────────────
# Usage:
#   ./installer/macos/build-pkg.sh [--version 1.0.0-rc1] [--arch arm64]
#
# Produces: installer/dist/IRIS-<version>-macos-<arch>.pkg
# Requires: macOS with pkgbuild and productbuild
# ──────────────────────────────────────────────────────────────────────────
set -euo pipefail

VERSION="1.1.0-rc6"
ARCH="$(uname -m)"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) VERSION="$2"; shift 2 ;;
        --arch)    ARCH="$2";    shift 2 ;;
        *)         echo "Unknown argument: $1"; exit 1 ;;
    esac
done

# Normalize arch
case "$ARCH" in
    x86_64|amd64) ARCH_LABEL="x64"   ;;
    aarch64|arm64) ARCH_LABEL="arm64" ;;
    *) echo "Unsupported arch: $ARCH"; exit 1 ;;
esac

echo "Building IRIS macOS .pkg v${VERSION} (${ARCH_LABEL})"

# ── Paths ─────────────────────────────────────────────────────────────────
DIST_DIR="$ROOT/installer/dist"
STAGE_DIR="$DIST_DIR/pkg-staging"
SCRIPTS_DIR="$DIST_DIR/pkg-scripts"
RESOURCES_DIR="$DIST_DIR/pkg-resources"
PKG_ID="dev.eclipsesoftworks.iris"
PKG_FILE="IRIS-${VERSION}-macos-${ARCH_LABEL}.pkg"
COMP_PKG="$DIST_DIR/iris-component.pkg"

# ── Clean ─────────────────────────────────────────────────────────────────
rm -rf "$STAGE_DIR" "$SCRIPTS_DIR" "$RESOURCES_DIR" "$COMP_PKG"
mkdir -p "$STAGE_DIR/usr/local/bin"
mkdir -p "$STAGE_DIR/usr/local/lib"
mkdir -p "$STAGE_DIR/usr/local/share/iris/examples"
mkdir -p "$STAGE_DIR/usr/local/share/iris/toolchain"
mkdir -p "$STAGE_DIR/usr/local/share/doc/iris"
mkdir -p "$SCRIPTS_DIR"
mkdir -p "$RESOURCES_DIR"
mkdir -p "$DIST_DIR"

# ── Build release binary ─────────────────────────────────────────────────
IRIS_BIN="$ROOT/target/release/iris"
if [[ ! -f "$IRIS_BIN" ]]; then
    echo "[1/6] Building release binary..."
    (cd "$ROOT" && cargo build --release)
else
    echo "[1/6] Using existing release binary."
fi
# Libraries that IRIS programs load when they need them.
HELPERS=(ui_host net_tls evolve_host)
for helper in "${HELPERS[@]}"; do
    if [[ ! -f "$ROOT/target/release/libiris_$helper.dylib" ]]; then
        (cd "$ROOT" && cargo build --release -p "iris_$helper") || true
    fi
done

# ── Stage files ───────────────────────────────────────────────────────────
echo "[2/6] Staging files..."

cp "$IRIS_BIN" "$STAGE_DIR/usr/local/bin/iris"
chmod 755 "$STAGE_DIR/usr/local/bin/iris"
if ! codesign -dv "$STAGE_DIR/usr/local/bin/iris" 2>&1 | grep -q 'Authority='; then
    strip "$STAGE_DIR/usr/local/bin/iris" 2>/dev/null || true
fi

# Strip quarantine
xattr -cr "$STAGE_DIR/usr/local/bin/iris" 2>/dev/null || true

for helper in "${HELPERS[@]}"; do
    lib="libiris_$helper.dylib"
    if [[ ! -f "$ROOT/target/release/$lib" ]]; then
        echo "  Warning: $lib was not built, so the package leaves it out" >&2
        continue
    fi
    for dest in "$STAGE_DIR/usr/local/lib/$lib" "$STAGE_DIR/usr/local/share/iris/$lib"; do
        cp "$ROOT/target/release/$lib" "$dest"
        chmod 755 "$dest"
        xattr -cr "$dest" 2>/dev/null || true
    done
    echo "  Bundled $lib"
done

# Examples
cp -R "$ROOT/examples/"* "$STAGE_DIR/usr/local/share/iris/examples/" 2>/dev/null || true

# Bundled LLVM toolchain
TOOLCHAIN_SRC="$ROOT/toolchain"
if [[ -d "$TOOLCHAIN_SRC" ]]; then
    cp -R "$TOOLCHAIN_SRC"/* "$STAGE_DIR/usr/local/share/iris/toolchain/" 2>/dev/null || true
    echo "  Bundled LLVM toolchain"
fi

# Docs, logo & LLVM_VERSION
cp "$ROOT/LLVM_VERSION" "$STAGE_DIR/usr/local/share/iris/" 2>/dev/null || true
cp "$ROOT/LICENSE" "$STAGE_DIR/usr/local/share/doc/iris/"
cp "$ROOT/README.md" "$STAGE_DIR/usr/local/share/doc/iris/"
ICON_SRC="$ROOT/installer/icon.png"
if [[ ! -f "$ICON_SRC" ]]; then ICON_SRC="$ROOT/logo/iris-logo.png"; fi
if [[ -f "$ICON_SRC" ]]; then
    cp "$ICON_SRC" "$STAGE_DIR/usr/local/share/iris/iris.png"
    cp "$ICON_SRC" "$RESOURCES_DIR/logo.png"
fi

# ── Post-install script ──────────────────────────────────────────────────
echo "[3/6] Creating installer scripts..."

cat > "$SCRIPTS_DIR/postinstall" << 'POSTEOF'
#!/bin/bash
# Post-install: ensure /usr/local/bin is in PATH
echo ""
echo "  ✅ IRIS Language installed successfully!"
echo ""
echo "  The iris command is available at /usr/local/bin/iris"
echo "  Run: iris --version"
echo ""

# Generate dynamic shell completions from the installed iris binary
if [[ -x "/usr/local/bin/iris" ]]; then
    COMP_DIR="/usr/local/share/zsh/site-functions"
    mkdir -p "$COMP_DIR" 2>/dev/null || true
    /usr/local/bin/iris completions zsh > "$COMP_DIR/_iris" 2>/dev/null || true
    if [[ -d "/usr/local/etc/bash_completion.d" ]]; then
        /usr/local/bin/iris completions bash > "/usr/local/etc/bash_completion.d/iris" 2>/dev/null || true
    fi
    if [[ -d "/usr/local/share/fish/vendor_completions.d" ]]; then
        /usr/local/bin/iris completions fish > "/usr/local/share/fish/vendor_completions.d/iris.fish" 2>/dev/null || true
    fi
fi
POSTEOF
chmod 755 "$SCRIPTS_DIR/postinstall"

# ── Resources (welcome, license, readme) ──────────────────────────────────
echo "[4/6] Creating package resources..."

cat > "$RESOURCES_DIR/welcome.html" << EOF
<html>
<body style="font-family: -apple-system, Helvetica, Arial; padding: 20px;">
<p><img src="logo.png" width="72" height="72" alt="IRIS Logo" /></p>
<h1>IRIS Language v${VERSION}</h1>
<p><strong>Intermediate Representation for Intelligent Systems</strong></p>
<p>This installer will install the IRIS programming language toolchain to
<code>/usr/local</code>:</p>
<ul>
  <li><strong>iris</strong> — compiler, REPL, LSP, and DAP server</li>
  <li><strong>stdlib</strong> — standard library modules</li>
  <li><strong>examples</strong> — example IRIS programs</li>
</ul>
<p>After installation, open a terminal and run:</p>
<pre>  iris --version</pre>
<p>For native compilation (optional), install Xcode Command Line Tools:</p>
<pre>  xcode-select --install</pre>
</body>
</html>
EOF

cp "$ROOT/LICENSE" "$RESOURCES_DIR/license.txt"

cat > "$RESOURCES_DIR/conclusion.html" << EOF
<html>
<body style="font-family: -apple-system, Helvetica, Arial; padding: 20px;">
<p><img src="logo.png" width="72" height="72" alt="IRIS Logo" /></p>
<h1>Installation Complete! 🎉</h1>
<p>IRIS has been installed to <code>/usr/local/bin/iris</code>.</p>
<h3>Quick Start</h3>
<pre>
  iris --version                    # verify install
  iris run hello.iris               # run a program
  iris build hello.iris -o hello    # compile native binary
  iris repl                         # interactive REPL
</pre>
<h3>VSCode Extension</h3>
<p>Install the IRIS extension for syntax highlighting, diagnostics, and debugging:</p>
<ol>
  <li>Open VSCode</li>
  <li>Search for "IRIS" in the Extensions Marketplace</li>
  <li>Or install from terminal: <code>code --install-extension iris-lang-*.vsix</code></li>
</ol>
<p>Documentation: <a href="https://github.com/Eclipse-Softworks/IRIS">github.com/Eclipse-Softworks/IRIS</a></p>
</body>
</html>
EOF

# Optionally sign all Mach-O binaries/libraries before building .pkg
if [[ -f "$SCRIPT_DIR/sign_and_notarize.sh" ]]; then
    bash "$SCRIPT_DIR/sign_and_notarize.sh" sign-binaries "$STAGE_DIR"
fi

# ── Build component package ──────────────────────────────────────────────
echo "[5/6] Building component package..."

pkgbuild \
    --root "$STAGE_DIR" \
    --identifier "$PKG_ID" \
    --version "$VERSION" \
    --scripts "$SCRIPTS_DIR" \
    --install-location "/" \
    "$COMP_PKG"

# ── Build distribution package ───────────────────────────────────────────
echo "[6/6] Building distribution package..."

cat > "$DIST_DIR/distribution.xml" << EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>IRIS Language v${VERSION}</title>
    <organization>${PKG_ID}</organization>
    <domains enable_localSystem="true" enable_currentUserHome="false"/>
    <options customize="never" require-scripts="false" hostArchitectures="x86_64,arm64"/>

    <welcome    file="welcome.html"/>
    <license    file="license.txt"/>
    <conclusion file="conclusion.html"/>

    <choices-outline>
        <line choice="default">
            <line choice="iris"/>
        </line>
    </choices-outline>

    <choice id="default"/>
    <choice id="iris" visible="false">
        <pkg-ref id="${PKG_ID}"/>
    </choice>

    <pkg-ref id="${PKG_ID}"
             version="${VERSION}"
             onConclusion="none">iris-component.pkg</pkg-ref>
</installer-gui-script>
EOF

productbuild \
    --distribution "$DIST_DIR/distribution.xml" \
    --resources "$RESOURCES_DIR" \
    --package-path "$DIST_DIR" \
    "$DIST_DIR/$PKG_FILE"

# ── Cleanup ───────────────────────────────────────────────────────────────
rm -rf "$STAGE_DIR" "$SCRIPTS_DIR" "$RESOURCES_DIR" "$COMP_PKG" "$DIST_DIR/distribution.xml"

echo ""
echo "  Package ready: $DIST_DIR/$PKG_FILE"
if [[ -f "$DIST_DIR/$PKG_FILE" ]]; then
    SIZE_MB=$(du -m "$DIST_DIR/$PKG_FILE" | awk '{print $1}')
    echo "  Size: ${SIZE_MB} MB"
fi
echo ""
echo "  Install with:"
echo "    sudo installer -pkg $PKG_FILE -target /"
echo "    # or double-click the .pkg file in Finder"
echo ""
echo "  To sign for distribution (optional):"
echo "    productsign --sign 'Developer ID Installer: ...' $PKG_FILE signed-$PKG_FILE"
echo ""
