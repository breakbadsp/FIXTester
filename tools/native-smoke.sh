#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
mode=${1:-host}
tmp=$(mktemp -d)
weston_container=""
cleanup() {
    if [[ -n "$weston_container" ]]; then
        "${container:-podman}" rm -f "$weston_container" >/dev/null 2>&1 || true
    fi
    if [[ -d "$tmp" ]]; then
        if ! rm -rf -- "$tmp" 2>/dev/null; then
            "${container:-podman}" run --rm -v "$tmp:/cleanup" "${build_image:-docker.io/library/almalinux:8}" \
                sh -c 'rm -rf /cleanup/* /cleanup/.[!.]* /cleanup/..?*' >/dev/null 2>&1 || true
            rm -rf -- "$tmp" 2>/dev/null || true
        fi
    fi
}
trap cleanup EXIT

if [[ "$mode" == host ]]; then
    echo "Host session: ${XDG_CURRENT_DESKTOP:-unknown} (${XDG_SESSION_TYPE:-unknown})"
    if [[ -n "${2:-}" ]]; then
        timeout 20 "$2" --smoke --data-dir "$tmp/smoke"
        timeout 25 "$2" --smoke-resize --data-dir "$tmp/resize"
    else
        cargo build --locked -p fixtester-desktop --bin fixtester
        timeout 20 cargo run --locked -p fixtester-desktop --bin fixtester -- --smoke --data-dir "$tmp/smoke"
        timeout 25 cargo run --locked -p fixtester-desktop --bin fixtester -- --smoke-resize --data-dir "$tmp/resize"
    fi
    exit
fi

if [[ "$mode" != alma && "$mode" != alma-asan ]]; then
    echo "Usage: $0 [host [binary] | alma [release-output] | alma-asan]" >&2
    exit 2
fi

cargo_cache=${CARGO_HOME:-$HOME/.cargo}
container=${FIXTESTER_CONTAINER:-podman}
build_image=localhost/fixtester-smoke-build:8
display_image=localhost/fixtester-smoke-display:8
bare_image=localhost/fixtester-smoke-bare:8
weston_image=localhost/fixtester-smoke-weston:latest
mkdir -p "$cargo_cache/registry" "$cargo_cache/git" "$tmp/tests"

"$container" build -t "$build_image" -f - "$tmp" <<'DOCKERFILE'
FROM docker.io/library/almalinux:8
RUN dnf -y install gcc && dnf clean all
DOCKERFILE

if [[ "$mode" == alma ]]; then
    toolchain=$(dirname "$(dirname "$(rustup which rustc)")")
    "$container" run --rm --network=host \
        -v "$PWD:/src:ro" -v "$toolchain:/rust:ro" -v "$cargo_cache/registry:/cargo/registry" -v "$cargo_cache/git:/cargo/git" \
        -v "$tmp:/output" -w /src -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/output -e TMPDIR=/output/tests \
        -e PATH=/rust/bin:/usr/bin:/bin "$build_image" \
        bash -ec 'cargo build --locked --release -p fixtester-desktop --bin fixtester
            cargo test --locked --release -p fixtester-desktop'

    binary=$tmp/release/fixtester
    max_glibc=$(objdump -T "$binary" | sed -n 's/.*(GLIBC_\([0-9.]*\)).*/\1/p' | sort -V | tail -n 1)
    if [[ -z "$max_glibc" || $(printf '%s\n' "$max_glibc" 2.28 | sort -V | tail -n 1) != 2.28 ]]; then
        echo "Unexpected maximum glibc symbol version: $max_glibc" >&2
        exit 1
    fi
    echo "Maximum glibc symbol version: $max_glibc"
    needed=$(objdump -p "$binary" | awk '$1 == "NEEDED" {print $2}')
    echo "$needed"
    if echo "$needed" | grep -qiE 'lib(GL|EGL|GLX|vulkan|drm|gbm)'; then
        echo "Unexpected GPU/OpenGL library in NEEDED: $needed" >&2
        exit 1
    fi
    ls -lh "$binary"
    sha256sum "$binary"
else
    nightly=${FIXTESTER_NIGHTLY:-$(rustup toolchain list | awk '/^nightly/{print $1; exit}')}
    if [[ -z "$nightly" ]]; then
        echo "alma-asan requires a nightly Rust toolchain (set FIXTESTER_NIGHTLY or install nightly)." >&2
        exit 1
    fi
    echo "Using nightly toolchain for AddressSanitizer: $nightly"
    toolchain=$(dirname "$(dirname "$(rustup which rustc --toolchain "$nightly")")")
    "$container" run --rm --network=host \
        -v "$PWD:/src:ro" -v "$toolchain:/rust:ro" -v "$cargo_cache/registry:/cargo/registry" -v "$cargo_cache/git:/cargo/git" \
        -v "$tmp:/output" -w /src -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/output -e TMPDIR=/output/tests \
        -e RUSTFLAGS="-Z sanitizer=address -C force-frame-pointers=yes" \
        -e ASAN_OPTIONS="detect_leaks=0:abort_on_error=1" \
        -e PATH=/rust/bin:/usr/bin:/bin "$build_image" \
        bash -ec 'cargo build --locked --target x86_64-unknown-linux-gnu -p fixtester-desktop --bin fixtester
            cargo test --locked --target x86_64-unknown-linux-gnu -p fixtester-desktop'

    binary=$tmp/x86_64-unknown-linux-gnu/debug/fixtester
fi

"$container" build -t "$display_image" -f - "$tmp" <<'DOCKERFILE'
FROM docker.io/library/almalinux:8
RUN dnf -y install epel-release && \
    dnf -y install \
        xorg-x11-server-Xvfb \
        openbox \
        wmctrl \
        xdotool \
        xorg-x11-utils \
        libwayland-client \
        libwayland-cursor \
        libxkbcommon \
        libxkbcommon-x11 \
        libXcursor \
        libXi \
        libXrandr \
        libXinerama \
        libasan \
    && dnf clean all
DOCKERFILE

"$container" build -t "$bare_image" -f - "$tmp" <<'DOCKERFILE'
FROM docker.io/library/almalinux:8
RUN dnf -y install \
        libX11 \
        libX11-xcb \
        libXcursor \
        libXi \
        libXrandr \
        libXinerama \
        libxkbcommon \
        libxkbcommon-x11 \
        libwayland-client \
        libwayland-cursor \
        libasan \
    && dnf clean all
DOCKERFILE

"$container" build -t "$weston_image" -f - "$tmp" <<'DOCKERFILE'
FROM docker.io/library/alpine:3.21
RUN apk add --no-cache weston weston-backend-headless weston-shell-desktop weston-xwayland xwayland font-dejavu
DOCKERFILE

echo "=== AlmaLinux 8 X11 + Openbox window lifecycle verification ($mode) ==="
"$container" run --rm -v "$binary:/fixtester:ro" -v "$tmp:/smoke" -e TMPDIR=/smoke \
    -e ASAN_OPTIONS="detect_leaks=0:abort_on_error=1" -e RUST_BACKTRACE=1 "$display_image" \
    bash -ec 'cat /etc/almalinux-release
        Xvfb :88 -screen 0 1920x1080x24 -nolisten tcp &
        xvfb=$!
        trap "kill \"\${app:-}\" \"\${ob:-}\" \"\$xvfb\" 2>/dev/null || true" EXIT
        for ((retry = 0; retry < 50; retry++)); do
            [[ -S /tmp/.X11-unix/X88 ]] && break
            sleep 0.1
        done
        export DISPLAY=:88

        openbox &
        ob=$!
        sleep 0.5

        timeout 20 /fixtester --smoke --data-dir /smoke/data-smoke
        timeout 30 /fixtester --smoke-resize --data-dir /smoke/data-resize

        /fixtester --data-dir /smoke/data-wm &
        app=$!
        win=""
        for ((retry = 0; retry < 100; retry++)); do
            if ! kill -0 "$app" 2>/dev/null; then
                wait "$app"
                echo "FIXTester exited before mapping window" >&2
                exit 1
            fi
            win=$(wmctrl -l | awk "/FIXTester/ {print \$1; exit}" || true)
            [[ -n "$win" ]] && break
            sleep 0.1
        done
        if [[ -z "$win" ]]; then
            echo "FIXTester window did not appear in openbox" >&2
            exit 1
        fi
        check_alive() {
            local step=$1
            if ! kill -0 "$app" 2>/dev/null; then
                set +e
                wait "$app"
                local rc=$?
                set -e
                echo "FIXTester crashed during WM step [$step] with exit $rc" >&2
                exit "$rc"
            fi
        }
        sleep 0.3
        check_alive initial
        wmctrl -i -r "$win" -b add,maximized_vert,maximized_horz
        sleep 0.4
        check_alive maximize
        wmctrl -i -r "$win" -b remove,maximized_vert,maximized_horz
        sleep 0.3
        check_alive unmaximize
        for _ in 1 2 3 4 5; do
            wmctrl -i -r "$win" -b add,maximized_vert,maximized_horz
            sleep 0.08
            wmctrl -i -r "$win" -b remove,maximized_vert,maximized_horz
            sleep 0.08
        done
        sleep 0.3
        check_alive rapid-maximize-toggle
        wmctrl -i -r "$win" -b add,fullscreen
        sleep 0.3
        check_alive fullscreen
        wmctrl -i -r "$win" -b remove,fullscreen
        sleep 0.3
        check_alive unfullscreen
        for dims in "960 600" "640 480" "1920 1080" "1200 800"; do
            read -r w h <<< "$dims"
            xdotool windowsize "$win" "$w" "$h"
            sleep 0.15
            check_alive "resize-${w}x${h}"
        done
        xdotool windowminimize "$win"
        sleep 0.3
        check_alive minimize
        wmctrl -i -a "$win"
        sleep 0.3
        check_alive restore
        wmctrl -i -r "$win" -b add,maximized_vert,maximized_horz
        sleep 0.4
        check_alive maximize-after-restore
        wmctrl -i -c "$win"
        for ((retry = 0; retry < 40; retry++)); do
            kill -0 "$app" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$app" 2>/dev/null; then
            kill "$app"
        fi
        wait "$app" || true
        echo "Verified AlmaLinux 8 X11 + Openbox maximize/resize lifecycle."'

echo "=== AlmaLinux 8 WSLg simulation (Weston Pixman + XWayland) ($mode) ==="
mkdir -p "$tmp/wslg-xdg" "$tmp/wslg-x11" "$tmp/wslg-data"
chmod 0700 "$tmp/wslg-xdg"
chmod 1777 "$tmp/wslg-x11"
cat <<'WCFG' > "$tmp/weston.ini"
[core]
idle-time=0
require-input=false

[output]
name=headless
mode=1920x1080
scale=1
WCFG

weston_container="fixtester-smoke-weston-$$"
"$container" run -d --name "$weston_container" \
    -v "$tmp/wslg-xdg:/run/xdg" \
    -v "$tmp/wslg-x11:/tmp/.X11-unix" \
    -v "$tmp/weston.ini:/etc/weston.ini:ro" \
    -e XDG_RUNTIME_DIR=/run/xdg \
    -e LIBGL_ALWAYS_SOFTWARE=1 \
    "$weston_image" \
    weston -B headless --renderer=pixman -c /etc/weston.ini -S wayland-0 --xwayland --log=/run/xdg/weston.log >/dev/null

for ((retry = 0; retry < 60; retry++)); do
    [[ -S "$tmp/wslg-xdg/wayland-0" && -S "$tmp/wslg-x11/X0" ]] && break
    sleep 0.1
done
if [[ ! -S "$tmp/wslg-xdg/wayland-0" || ! -S "$tmp/wslg-x11/X0" ]]; then
    echo "Weston failed to expose Wayland/XWayland sockets" >&2
    cat "$tmp/wslg-xdg/weston.log" >&2 || true
    exit 1
fi

"$container" run --rm \
    -v "$binary:/fixtester:ro" \
    -v "$tmp/wslg-xdg:/run/xdg" \
    -v "$tmp/wslg-x11:/tmp/.X11-unix" \
    -v "$tmp/wslg-data:/smoke/data" \
    -e XDG_RUNTIME_DIR=/run/xdg \
    -e WAYLAND_DISPLAY=wayland-0 \
    -e DISPLAY=:0 \
    -e WSL_DISTRO_NAME=AlmaLinux-8 \
    -e ASAN_OPTIONS="detect_leaks=0:abort_on_error=1" \
    -e RUST_BACKTRACE=1 \
    "$bare_image" \
    bash -ec 'if ldconfig -p | grep -qiE "lib(EGL|GL|GLX|vulkan)\.so"; then
            echo "Unexpected OpenGL/EGL/Vulkan library in bare AlmaLinux 8 runtime image!" >&2
            ldconfig -p | grep -iE "lib(EGL|GL|GLX|vulkan)\.so" >&2
            exit 1
        fi
        echo "Confirmed zero OpenGL/EGL/Vulkan libraries in bare AlmaLinux 8 runtime container."
        WINIT_UNIX_BACKEND=wayland timeout 20 /fixtester --smoke --data-dir /smoke/data/wayland
        timeout 30 /fixtester --smoke-resize --data-dir /smoke/data'

weston_state=$("$container" inspect "$weston_container" --format '{{.State.Status}}')
if [[ "$weston_state" != running ]]; then
    echo "Weston compositor crashed during WSLg maximize test (state=$weston_state)!" >&2
    cat "$tmp/wslg-xdg/weston.log" >&2 || true
    exit 1
fi
echo "Verified AlmaLinux 8 WSLg (Weston Pixman + XWayland) maximize/resize lifecycle."

echo "=== Stock bare-minimum AlmaLinux 8 headless --web verification ($mode) ==="
mkdir -p "$tmp/web-data"
"$container" run --rm \
    -v "$binary:/fixtester:ro" \
    -v "$tmp/web-data:/smoke/web" \
    -e ASAN_OPTIONS="detect_leaks=0:abort_on_error=1" \
    -e RUST_BACKTRACE=1 \
    "$( [[ "$mode" == alma-asan ]] && echo "$bare_image" || echo "docker.io/library/almalinux:8" )" \
    bash -ec 'if [[ -z "${ASAN_OPTIONS:-}" ]] || [[ "$(rpm -q libX11 2>/dev/null || true)" == *"not installed"* ]]; then
            echo "Running --web on stock AlmaLinux 8 with ZERO X11, ZERO Wayland, ZERO Mesa, ZERO OpenGL!"
        fi
        /fixtester --web --listen 0.0.0.0:18080 --token smoke-token --data-dir /smoke/web &
        web_pid=$!
        trap "kill \$web_pid 2>/dev/null || true; wait \$web_pid 2>/dev/null || true" EXIT
        for ((retry = 0; retry < 50; retry++)); do
            curl -fsS http://127.0.0.1:18080/api/health >/dev/null 2>&1 && break
            sleep 0.1
        done
        curl -fsS http://127.0.0.1:18080/ -o /tmp/workstation.html
        grep -q "FIXTester Web Workstation" /tmp/workstation.html
        code=$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:18080/api/snapshot)
        if [[ "$code" != "401" ]]; then
            echo "Expected 401 without token, got $code" >&2
            exit 1
        fi
        H="Authorization: Bearer smoke-token"
        curl -fsS -H "$H" -H "Content-Type: application/json" \
            -d "{\"id\":null,\"name\":\"Broker\",\"version\":\"FIX.4.4\",\"sender\":\"BRK\",\"target\":\"CLI\",\"role\":\"acceptor\",\"address\":\"127.0.0.1:19876\",\"heartbeat\":30}" \
            http://127.0.0.1:18080/api/profiles >/dev/null
        curl -fsS -H "$H" -H "Content-Type: application/json" \
            -d "{\"id\":null,\"name\":\"Client\",\"version\":\"FIX.4.4\",\"sender\":\"CLI\",\"target\":\"BRK\",\"role\":\"initiator\",\"address\":\"127.0.0.1:19876\",\"heartbeat\":30}" \
            http://127.0.0.1:18080/api/profiles >/dev/null
        curl -fsS -H "$H" -H "Content-Type: application/json" \
            -d "{\"enabled\":true,\"new_rule\":{\"response\":\"full_fill\",\"quantity\":\"\",\"price\":\"\",\"text\":\"\"},\"replace_rule\":{\"response\":\"manual\",\"quantity\":\"\",\"price\":\"\",\"text\":\"\"},\"cancel_rule\":{\"response\":\"manual\",\"quantity\":\"\",\"price\":\"\",\"text\":\"\"}}" \
            http://127.0.0.1:18080/api/sessions/1/automation >/dev/null
        curl -fsS -X POST -H "$H" http://127.0.0.1:18080/api/sessions/1/start >/dev/null
        for ((retry = 0; retry < 50; retry++)); do
            curl -fsS -H "$H" "http://127.0.0.1:18080/api/snapshot?profile=1" | grep -q "\"phase\":\"Listening\"" && break
            sleep 0.1
        done
        curl -fsS -X POST -H "$H" http://127.0.0.1:18080/api/sessions/2/start >/dev/null
        for ((retry = 0; retry < 50; retry++)); do
            curl -fsS -H "$H" "http://127.0.0.1:18080/api/snapshot?profile=2" | grep -q "\"active\":true" && break
            sleep 0.1
        done
        curl -fsS -H "$H" -H "Content-Type: application/json" \
            -d "{\"kind\":\"new\",\"symbol\":\"AAPL\",\"side\":\"1\",\"order_type\":\"2\",\"quantity\":\"100\",\"price\":\"195.25\"}" \
            http://127.0.0.1:18080/api/sessions/2/order >/dev/null
        filled=0
        for ((retry = 0; retry < 50; retry++)); do
            if curl -fsS -H "$H" "http://127.0.0.1:18080/api/snapshot?profile=2" | grep -q "\"cum_qty\":\"100\""; then
                filled=1
                break
            fi
            sleep 0.1
        done
        if [[ "$filled" != "1" ]]; then
            echo "Expected automated full fill via --web API!" >&2
            exit 1
        fi
        echo "Verified FIXTester --web end-to-end FIX loopback + auth on bare AlmaLinux 8."'

if [[ "$mode" == alma && -n "${2:-}" ]]; then
    install -m 0755 "$binary" "$2"
fi
