#!/usr/bin/env bash
# Finish the Zed.app produced by upstream's script/bundle-mac and package it:
#   1. add libpdfium.dylib to Contents/Frameworks (plus its licenses),
#   2. stamp build info into Info.plist,
#   3. ad-hoc sign the whole bundle again and verify the signature,
#   4. smoke test the binaries and the PDFium library,
#   5. write <dist_dir>/Zed-PDF-<tag>-aarch64.{zip,dmg}, .sha256 files and build-id.txt.
#
# Usage: scripts/package-mac.sh <zed_src_dir> <upstream_tag> <dist_dir>
#
# Environment:
#   PDFIUM_VERSION   required: chromium build number of bblanchon/pdfium-binaries (e.g. 8179)
#   PDFIUM_SHA256    optional: expected sha256 of pdfium-mac-arm64.tgz (checked when set)
#   BUILD_ID         optional: identifier stamped as ZedPDFBuildID (default: pdf-<tag>)
#   ZED_UPDATE_EXPLANATION  optional: if set, checked to be compiled into the zed binary
#   APP_PATH         optional: the Zed.app to finish (default: where bundle-mac leaves it)

set -euo pipefail

die() {
    echo "error: $*" >&2
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        echo "::error title=package-mac::$*"
    fi
    exit 1
}

warn() {
    echo "warning: $*" >&2
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        echo "::warning title=package-mac::$*"
    fi
}

section() {
    echo
    echo "==> $*"
}

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <zed_src_dir> <upstream_tag> <dist_dir>" >&2
    exit 2
fi

src_dir="$(cd "$1" && pwd)"
tag="$2"
mkdir -p "$3"
dist_dir="$(cd "$3" && pwd)"

: "${PDFIUM_VERSION:?PDFIUM_VERSION must be set (e.g. 8179)}"
[[ "$PDFIUM_VERSION" =~ ^[0-9]+$ ]] || die "PDFIUM_VERSION must be a chromium build number, got '$PDFIUM_VERSION'"

target_triple="aarch64-apple-darwin"
# bundle-mac moves the finished bundle into the DMG staging directory.
app="${APP_PATH:-$src_dir/target/$target_triple/release/dmg/Zed.app}"
[[ -d "$app" ]] || die "app bundle not found at $app (did script/bundle-mac run?)"

release_tag="pdf-$tag"
build_id="${BUILD_ID:-$release_tag}"
artifact="Zed-PDF-$tag-aarch64"
pdfium_url="https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/$PDFIUM_VERSION/pdfium-mac-arm64.tgz"

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

plist="$app/Contents/Info.plist"
frameworks="$app/Contents/Frameworks"
dylib="$frameworks/libpdfium.dylib"

section "Adding PDFium chromium/$PDFIUM_VERSION"
curl -fsSL --retry 5 --retry-delay 5 -o "$work_dir/pdfium.tgz" "$pdfium_url"
actual_sha="$(shasum -a 256 "$work_dir/pdfium.tgz" | awk '{print $1}')"
if [[ -n "${PDFIUM_SHA256:-}" ]]; then
    [[ "$actual_sha" == "$PDFIUM_SHA256" ]] ||
        die "pdfium-mac-arm64.tgz sha256 is $actual_sha, expected $PDFIUM_SHA256"
    echo "sha256 OK: $actual_sha"
else
    warn "PDFIUM_SHA256 is not set; pin this value: $actual_sha"
fi
mkdir "$work_dir/pdfium"
tar -xzf "$work_dir/pdfium.tgz" -C "$work_dir/pdfium"
grep -qx "BUILD=$PDFIUM_VERSION" "$work_dir/pdfium/VERSION" ||
    die "downloaded PDFium is not build $PDFIUM_VERSION: $(tr '\n' ' ' <"$work_dir/pdfium/VERSION")"

# bundle-mac recreates Contents/Frameworks, so this must run after it.
mkdir -p "$frameworks"
cp "$work_dir/pdfium/lib/libpdfium.dylib" "$dylib"
chmod 0755 "$dylib"
mkdir -p "$app/Contents/Resources/pdfium"
cp "$work_dir/pdfium/LICENSE" "$work_dir/pdfium/VERSION" "$app/Contents/Resources/pdfium/"
if [[ -d "$work_dir/pdfium/licenses" ]]; then
    cp -R "$work_dir/pdfium/licenses" "$app/Contents/Resources/pdfium/"
fi
ls -l "$dylib"

section "Stamping Info.plist"
plutil -replace ZedPDFBuildID -string "$build_id" "$plist"
plutil -replace ZedPDFUpstreamTag -string "$tag" "$plist"
plutil -replace ZedPDFPdfiumVersion -string "$PDFIUM_VERSION" "$plist"
plutil -lint "$plist"
short_version="$(plutil -extract CFBundleShortVersionString raw -o - "$plist")"
bundle_id="$(plutil -extract CFBundleIdentifier raw -o - "$plist")"
echo "CFBundleShortVersionString=$short_version CFBundleIdentifier=$bundle_id ZedPDFBuildID=$build_id"
expected_version="${tag#v}"
[[ "$short_version" == "${expected_version%-pre}" ]] ||
    die "CFBundleShortVersionString is $short_version, expected ${expected_version%-pre}"
[[ "$bundle_id" == "dev.zed.Zed" ]] || die "unexpected bundle identifier $bundle_id (release channel is not stable?)"

section "Ad-hoc signing"
# bundle-mac signs without certificates using these entitlements (associated
# domains removed); keep them so the bundle matches an upstream unsigned build.
entitlements="$app/Contents/Resources/zed.entitlements"
codesign --force --sign - "$dylib"
if [[ -f "$entitlements" ]]; then
    codesign --force --deep --entitlements "$entitlements" --sign - "$app"
else
    warn "no $entitlements from bundle-mac; signing without entitlements"
    codesign --force --deep --sign - "$app"
fi
codesign --verify --deep --strict --verbose=2 "$app"
codesign --display --verbose=2 "$app" 2>&1 | sed 's/^/  /'

section "Checking libpdfium.dylib"
file "$dylib"
archs="$(lipo -archs "$dylib")"
[[ " $archs " == *" arm64 "* ]] || die "libpdfium.dylib has architectures '$archs', expected arm64"
otool -L "$dylib"
cat >"$work_dir/pdfium_smoke.c" <<'EOF'
/* Load libpdfium the way the app does (dlopen by path), resolve a few
   symbols and open a tiny in-memory PDF. */
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>

typedef void (*init_fn)(void);
typedef void *(*load_fn)(const void *, size_t, const char *);
typedef int (*count_fn)(void *);
typedef void (*close_fn)(void *);

static const char pdf[] =
    "%PDF-1.4\n"
    "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n"
    "2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n"
    "3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj\n"
    "trailer<</Root 1 0 R>>\n"
    "%%EOF\n";

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    void *lib = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!lib) { fprintf(stderr, "dlopen failed: %s\n", dlerror()); return 1; }
    const char *required[] = {"FPDF_InitLibrary", "FPDF_DestroyLibrary", "FPDF_LoadMemDocument64",
                              "FPDF_GetPageCount", "FPDF_CloseDocument", "FPDF_LoadPage",
                              "FPDF_RenderPageBitmap", "FPDFBitmap_Create", "FPDFText_LoadPage", NULL};
    for (int i = 0; required[i]; i++) {
        if (!dlsym(lib, required[i])) { fprintf(stderr, "missing symbol %s\n", required[i]); return 1; }
    }
    init_fn init = (init_fn)dlsym(lib, "FPDF_InitLibrary");
    init_fn destroy = (init_fn)dlsym(lib, "FPDF_DestroyLibrary");
    load_fn load = (load_fn)dlsym(lib, "FPDF_LoadMemDocument64");
    count_fn count = (count_fn)dlsym(lib, "FPDF_GetPageCount");
    close_fn close_doc = (close_fn)dlsym(lib, "FPDF_CloseDocument");
    init();
    void *doc = load(pdf, strlen(pdf), NULL);
    if (!doc) { fprintf(stderr, "FPDF_LoadMemDocument64 failed\n"); return 1; }
    int pages = count(doc);
    close_doc(doc);
    destroy();
    if (pages != 1) { fprintf(stderr, "expected 1 page, got %d\n", pages); return 1; }
    printf("libpdfium OK: loaded, symbols resolved, test document has %d page\n", pages);
    return 0;
}
EOF
cc -O1 -o "$work_dir/pdfium_smoke" "$work_dir/pdfium_smoke.c"
"$work_dir/pdfium_smoke" "$dylib"

section "Smoke testing the app binaries"
cli_version="$("$app/Contents/MacOS/cli" --version)"
echo "cli --version: $cli_version"
[[ "$cli_version" == *"$short_version"* ]] || die "cli --version did not report $short_version"
"$app/Contents/MacOS/zed" --help >/dev/null || die "zed --help failed"
echo "zed --help: OK"
if "$app/Contents/MacOS/zed" --dump-all-actions >"$work_dir/actions.json" 2>"$work_dir/actions.err"; then
    pdf_actions="$(grep -oi '"name": *"[a-z0-9_]*pdf[a-z0-9_]*::[a-z0-9_]*"' "$work_dir/actions.json" | sed 's/.*"\(.*\)"$/\1/' | sort -u | paste -sd ' ' - || true)"
    if [[ -n "$pdf_actions" ]]; then
        echo "PDF actions registered: $pdf_actions"
    else
        warn "zed --dump-all-actions lists no pdf actions; is pdf_viewer initialized?"
    fi
else
    cat "$work_dir/actions.err" >&2
    warn "zed --dump-all-actions failed (flag removed upstream?); skipped the action check"
fi
if [[ -n "${ZED_UPDATE_EXPLANATION:-}" ]]; then
    LC_ALL=C grep -aqF "$ZED_UPDATE_EXPLANATION" "$app/Contents/MacOS/zed" ||
        die "ZED_UPDATE_EXPLANATION is not compiled into the zed binary; the auto-updater would replace this build"
    echo "Auto-update disabled: ZED_UPDATE_EXPLANATION is compiled in"
fi

section "Packaging"
zip_path="$dist_dir/$artifact.zip"
dmg_path="$dist_dir/$artifact.dmg"
rm -f "$zip_path" "$dmg_path"
ditto -c -k --sequesterRsrc --keepParent "$app" "$zip_path"

# Check that the archive round-trips with a valid signature.
mkdir "$work_dir/unzipped"
ditto -x -k "$zip_path" "$work_dir/unzipped"
codesign --verify --deep --strict "$work_dir/unzipped/Zed.app"
echo "Zip verified: $(du -h "$zip_path" | cut -f1)"

# The DMG is a convenience for manual installs; the updater uses the zip.
ln -s /Applications "$work_dir/unzipped/Applications"
dmg_ok=false
for attempt in 1 2 3; do
    if hdiutil create -volname "Zed PDF" -srcfolder "$work_dir/unzipped" -ov -format UDZO "$dmg_path"; then
        dmg_ok=true
        break
    fi
    echo "hdiutil create failed (attempt $attempt)" >&2
    sleep 10
done
if [[ "$dmg_ok" != true ]]; then
    rm -f "$dmg_path"
    warn "could not create the DMG; publishing the zip only"
fi

(
    cd "$dist_dir"
    for f in "$artifact.zip" "$artifact.dmg"; do
        if [[ -f "$f" ]]; then
            shasum -a 256 "$f" >"$f.sha256"
        fi
    done
)
echo "$build_id" >"$dist_dir/build-id.txt"

section "Artifacts"
ls -l "$dist_dir"
cat "$dist_dir"/*.sha256
