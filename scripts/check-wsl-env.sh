#!/usr/bin/env bash
set -euo pipefail

probe_path() {
  local label=$1 path=$2 type=$3 missing=${4:-MISSING or unavailable}
  if [[ $type == socket && -S $path ]] ||
    [[ $type == device && -c $path && -r $path && -w $path ]] ||
    [[ $type == runtime && -d $path && -O $path && -w $path && -x $path ]]; then
    printf '%-22s OK (%s)\n' "$label" "$path"
  else
    printf '%-22s %s (%s)\n' "$label" "$missing" "$path"
  fi
}

probe_command() {
  local result
  if result=$(command -v "$1"); then
    printf '%-22s %s%s\n' "$1" "$result" "${2:+ ($2)}"
  else
    printf '%-22s MISSING%s\n' "$1" "${2:+ ($2)}"
  fi
}

probe_library() {
  if python3 -I -c 'import ctypes, sys; ctypes.CDLL(sys.argv[1])' "$1" 2>/dev/null; then
    printf '%-22s OK\n' "$1"
  else
    printf '%-22s MISSING or not loadable (checked with Python ctypes)\n' "$1"
  fi
}

probe_package() {
  local status
  if command -v dpkg-query >/dev/null &&
    status=$(dpkg-query -W -f='${db:Status-Status} ${Version}' -- "$1" 2>/dev/null) &&
    [[ $status == 'installed '* ]]; then
    printf '%-22s %s%s\n' "$1" "${status#installed }" "${2:+ ($2)}"
  else
    printf '%-22s MISSING%s\n' "$1" "${2:+ ($2)}"
  fi
}

printf 'WSL distro: %s\n' "${WSL_DISTRO_NAME:-unknown}"
if [[ -r /etc/os-release ]]; then
  sed -n 's/^PRETTY_NAME=/OS: /p' /etc/os-release
fi
printf 'Kernel: %s\n' "$(uname -r)"

user=$(id -un)
uid=$(id -u)
printf '\nDesktop user\n'
printf 'Current user: %s (UID %s)\n' "$user" "$uid"
if [[ $uid == 0 ]]; then
  printf 'Non-root account: REQUIRED (root login detected)\n'
else
  printf 'Non-root account: OK\n'
fi
# sudo-rs on Ubuntu 26.04 can reject -n -v even when a command can run noninteractively.
if sudo -n true >/dev/null 2>&1; then
  printf 'Non-interactive sudo: OK (sudo -n true)\n'
else
  printf 'Non-interactive sudo: unavailable (sudo -n true, interactive setup may prompt for a password)\n'
fi

printf '\nSystemd\n'
printf 'PID 1: %s\n' "$(ps -p 1 -o comm=)"
if [[ -r /etc/wsl.conf ]]; then
  awk '
    /^[[:space:]]*\[/ { in_boot = ($0 ~ /^[[:space:]]*\[boot\][[:space:]]*([;#].*)?$/) }
    in_boot && /^[[:space:]]*systemd[[:space:]]*=/ { print "/etc/wsl.conf: " $0; found = 1 }
    END { if (!found) print "/etc/wsl.conf: [boot] systemd unset" }
  ' /etc/wsl.conf
else
  printf '/etc/wsl.conf: unavailable\n'
fi
if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
  probe_path XDG_RUNTIME_DIR "$XDG_RUNTIME_DIR" runtime
else
  printf '%-22s unset\n' XDG_RUNTIME_DIR
fi
probe_path 'User runtime directory' "/run/user/$uid" runtime
if linger=$(loginctl show-user "$user" -p Linger 2>/dev/null); then
  printf 'loginctl: %s\n' "$linger"
else
  printf 'loginctl: user linger status unavailable\n'
fi
user_manager=$(systemctl --user is-system-running 2>/dev/null) || true
printf 'systemctl --user: %s\n' "${user_manager:-unavailable}"

printf '\nWSLg\n'
printf 'WAYLAND_DISPLAY=%s DISPLAY=%s\n' "${WAYLAND_DISPLAY:-unset}" "${DISPLAY:-unset}"
probe_path wayland-0 /mnt/wslg/runtime-dir/wayland-0 socket
probe_path X11-0 /tmp/.X11-unix/X0 socket
probe_path PulseServer /mnt/wslg/PulseServer socket 'MISSING (optional, may appear after cold boot)'
probe_path /dev/dxg /dev/dxg device

printf '\nClipboard bridge libraries\n'
probe_library libX11.so.6
probe_library libXfixes.so.3

printf '\nCommands\n'
for binary in plasma_session kwin_wayland dbus-daemon kscreen-doctor xauth fcitx5; do
  probe_command "$binary"
done
probe_command wl-copy 'optional utility'
probe_command wl-paste 'optional utility'

printf '\nInstalled package versions\n'
for package in plasma-desktop plasma-workspace kwin-wayland xwayland dbus dbus-user-session \
  kscreen libx11-6 libxfixes3 xauth fcitx5 fcitx5-chinese-addons fonts-noto-cjk; do
  probe_package "$package"
done
probe_package wl-clipboard 'optional utility'
