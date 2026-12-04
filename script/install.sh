#!/usr/bin/env sh
set -eu

# Downloads a Nidavellir tarball from the self-hosted update feed and unpacks
# it into ~/.local/.

no_prebuilt() {
    platform_arch="$1"
    printf 'No prebuilt Nidavellir package could be downloaded for %s (channel: %s, version: %s).\n\n' "$platform_arch" "$channel" "$ZED_VERSION"
    cat <<'EOT'
If there is no prebuilt build for this platform, build Nidavellir from source:

    git clone https://github.com/whitecat1331/Nidavellir.git
    cd Nidavellir
    ./script/linux            # Linux: install build dependencies
    ./script/bundle-linux     # Linux: builds target/release/zed-linux-<arch>.tar.gz

Then install the bundle:

    ZED_BUNDLE_PATH=target/release/zed-linux-<arch>.tar.gz ./script/install.sh

Use ./script/bundle-mac on macOS instead. Build with ZED_UPDATE_EXPLANATION
set so the app's Update button points at a rebuild, not a binary download:

    ZED_UPDATE_EXPLANATION="This is a source build; rebuild it to update." \
        ./script/bundle-linux
EOT
}

verify_checksum() {
    file="$1"
    name="$2"
    if [ -n "${ZED_SKIP_CHECKSUM:-}" ]; then
        echo "Skipping checksum verification (ZED_SKIP_CHECKSUM is set)"
        return 0
    fi
    sums="$temp/sha256sums.txt"
    if ! curl "$FEED_URL/releases/$channel/$ZED_VERSION/sha256sums.txt" > "$sums"; then
        echo "Failed to download checksums for $name." >&2
        echo "Re-run with ZED_SKIP_CHECKSUM=1 to install without verification." >&2
        return 1
    fi
    expected="$(awk -v published="$name" '$2 == published { print $1 }' "$sums")"
    if [ -z "$expected" ]; then
        echo "No checksum is published for $name." >&2
        echo "Re-run with ZED_SKIP_CHECKSUM=1 to install without verification." >&2
        return 1
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$file" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$file" | awk '{ print $1 }')"
    else
        echo "No sha256sum or shasum available to verify $name." >&2
        echo "Re-run with ZED_SKIP_CHECKSUM=1 to install without verification." >&2
        return 1
    fi
    if [ "$expected" != "$actual" ]; then
        echo "Checksum mismatch for $name:" >&2
        echo "  expected $expected" >&2
        echo "  actual   $actual" >&2
        return 1
    fi
    echo "Checksum verified: $name"
}

main() {
    platform="$(uname -s)"
    arch="$(uname -m)"
    # The fork builds a single `dev` channel (crates/zed/RELEASE_CHANNEL), so the
    # feed has no `stable` release to install.
    channel="${ZED_CHANNEL:-dev}"
    ZED_VERSION="${ZED_VERSION:-latest}"
    # The self-hosted update feed; override for staging/local installer tests.
    FEED_URL="${NIDAVELLIR_FEED_URL:-https://nidavellir.postabuild.com}"
    # Use TMPDIR if available (for environments with non-standard temp directories)
    if [ -n "${TMPDIR:-}" ] && [ -d "${TMPDIR}" ]; then
        temp="$(mktemp -d "$TMPDIR/zed-XXXXXX")"
    else
        temp="$(mktemp -d "/tmp/zed-XXXXXX")"
    fi

    if [ "$platform" = "Darwin" ]; then
        platform="macos"
    elif [ "$platform" = "Linux" ]; then
        platform="linux"
    else
        echo "Unsupported platform $platform"
        exit 1
    fi

    case "$platform-$arch" in
        macos-arm64* | linux-arm64* | linux-aarch64)
            arch="aarch64"
            ;;
        macos-x86* | linux-x86*)
            arch="x86_64"
            ;;
        *)
            no_prebuilt "$platform-$arch"
            exit 1
            ;;
    esac

    if command -v curl >/dev/null 2>&1; then
        curl () {
            command curl -fL "$@"
        }
    elif command -v wget >/dev/null 2>&1; then
        curl () {
            wget -O- "$@"
        }
    else
        echo "Could not find 'curl' or 'wget' in your path"
        exit 1
    fi

    "$platform" "$@"

    if [ "$(command -v zed)" = "$HOME/.local/bin/zed" ]; then
        echo "Nidavellir has been installed. Run with 'zed'"
    else
        echo "To run Zed from your terminal, you must add ~/.local/bin to your PATH"
        echo "Run:"

        case "$SHELL" in
            *zsh)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.zshrc"
                echo "   source ~/.zshrc"
                ;;
            *fish)
                echo "   fish_add_path -U $HOME/.local/bin"
                ;;
            *)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.bashrc"
                echo "   source ~/.bashrc"
                ;;
        esac

        echo "To run Zed now, '~/.local/bin/zed'"
    fi
}

linux() {
    if [ -n "${ZED_BUNDLE_PATH:-}" ]; then
        cp "$ZED_BUNDLE_PATH" "$temp/zed-linux-$arch.tar.gz"
    else
        echo "Downloading Nidavellir version: $ZED_VERSION"
        if ! curl "$FEED_URL/releases/$channel/$ZED_VERSION/download?asset=zed&arch=$arch&os=linux" > "$temp/zed-linux-$arch.tar.gz"; then
            no_prebuilt "linux-$arch"
            return 1
        fi
        verify_checksum "$temp/zed-linux-$arch.tar.gz" "zed-linux-$arch"
    fi

    suffix=""
    if [ "$channel" != "stable" ]; then
        suffix="-$channel"
    fi

    appid=""
    case "$channel" in
      stable)
        appid="dev.nidavellir.Nidavellir"
        ;;
      nightly)
        appid="dev.nidavellir.Nidavellir-Nightly"
        ;;
      preview)
        appid="dev.nidavellir.Nidavellir-Preview"
        ;;
      dev)
        appid="dev.nidavellir.Nidavellir-Dev"
        ;;
      *)
        echo "Unknown release channel: ${channel}. Using stable app ID."
        appid="dev.nidavellir.Nidavellir"
        ;;
    esac

    # Unpack
    rm -rf "$HOME/.local/zed$suffix.app"
    mkdir -p "$HOME/.local/zed$suffix.app"
    tar -xzf "$temp/zed-linux-$arch.tar.gz" -C "$HOME/.local/"

    zed_editor="$HOME/.local/zed$suffix.app/libexec/zed-editor"
    if [ -f "$zed_editor" ] && command -v ldd >/dev/null 2>&1; then
        missing="$(ldd "$zed_editor" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p')"
        if [ -n "$missing" ]; then
            echo "Warning: your system is missing libraries that Nidavellir needs:"
            echo "$missing" | sed 's/^/    /'
            echo "Install them with your package manager, or Zed will fail to start."
        fi
    fi

    # Setup ~/.local directories
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"

    # Link the binary
    if [ -f "$HOME/.local/zed$suffix.app/bin/zed" ]; then
        ln -sf "$HOME/.local/zed$suffix.app/bin/zed" "$HOME/.local/bin/zed"
    else
        # support for versions before 0.139.x.
        ln -sf "$HOME/.local/zed$suffix.app/bin/cli" "$HOME/.local/bin/zed"
    fi

    # Copy .desktop file
    desktop_file_path="$HOME/.local/share/applications/${appid}.desktop"
    src_dir="$HOME/.local/zed$suffix.app/share/applications"
    if [ -f "$src_dir/${appid}.desktop" ]; then
        cp "$src_dir/${appid}.desktop" "${desktop_file_path}"
    else
        # Fallback for older tarballs
        cp "$src_dir/zed$suffix.desktop" "${desktop_file_path}"
    fi
    sed -i "s|Icon=nidavellir|Icon=$HOME/.local/zed$suffix.app/share/icons/hicolor/512x512/apps/nidavellir.png|g" "${desktop_file_path}"
    sed -i "s|Exec=zed|Exec=$HOME/.local/zed$suffix.app/bin/zed|g" "${desktop_file_path}"
}

macos() {
    echo "Downloading Nidavellir version: $ZED_VERSION"
    if ! curl "$FEED_URL/releases/$channel/$ZED_VERSION/download?asset=zed&os=macos&arch=$arch" > "$temp/Zed-$arch.dmg"; then
        no_prebuilt "macos-$arch"
        return 1
    fi
    verify_checksum "$temp/Zed-$arch.dmg" "zed-macos-$arch"
    hdiutil attach -quiet "$temp/Zed-$arch.dmg" -mountpoint "$temp/mount"
    app="$(cd "$temp/mount/"; echo *.app)"
    echo "Installing $app"
    if [ -d "/Applications/$app" ]; then
        echo "Removing existing $app"
        rm -rf "/Applications/$app"
    fi
    ditto "$temp/mount/$app" "/Applications/$app"
    hdiutil detach -quiet "$temp/mount"

    mkdir -p "$HOME/.local/bin"
    # Link the binary
    ln -sf "/Applications/$app/Contents/MacOS/cli" "$HOME/.local/bin/zed"
}

main "$@"
