#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: setup_plasma_ubuntu.sh [--dry-run] [--desktop-user <name>] [-h|--help]\n'
  printf 'Set up KDE Plasma in Ubuntu WSL with independent confirmation for each change.\n'
}

valid_desktop_name() {
  local LC_ALL=C
  [[ $1 != root && $1 =~ ^[a-z_][a-z0-9_.-]{0,62}\$?$ ]]
}

normal_accounts() {
  local name password uid gid gecos directory shell resolved
  while IFS=: read -r name password uid gid gecos directory shell; do
    [[ $uid =~ ^[0-9]+$ ]] && (( uid >= 1000 && uid < 65534 )) || continue
    [[ $directory == /* && -x $shell ]] || continue
    case "${shell##*/}" in false|nologin|sync|shutdown|halt) continue ;; esac
    grep -Fxq -- "$shell" /etc/shells || continue
    resolved=$(realpath -m -- "$directory") || continue
    [[ $resolved != / && $resolved != /root && $resolved != /root/* ]] || continue
    printf '%s:%s:%s:%s\n' "$name" "$uid" "$directory" "$shell"
  done
}

normal_account() {
  getent passwd "$1" | normal_accounts || return 1
}

interactive_terminal() {
  [[ -t 0 && -t 1 ]]
}

ubuntu_wsl() {
  [[ -n "${WSL_DISTRO_NAME-}" ]] && grep -qx 'ID=ubuntu' /etc/os-release
}

confirm() {
  local answer
  printf '%s [y/N] ' "$1" >&2
  read -r answer || return 1
  [[ "$answer" == [Yy] || "$answer" == [Yy][Ee][Ss] ]]
}

run_admin() {
  if (( EUID == 0 )); then
    "$@"
  else
    sudo -- "$@"
  fi
}

run_desktop() {
  local account=$1
  shift
  if (( EUID == 0 )); then
    runuser -u "$account" -- "$@"
  elif [[ $(id -un) == "$account" ]]; then
    "$@"
  else
    sudo -H -u "$account" -- "$@"
  fi
}

set_ini_key() {
  local path=$1 section=$2 key=$3 value=$4
  shift 4
  "$@" - "$path" "$section" "$key" "$value" <<'PY'
from pathlib import Path
import atexit
import os
import re
import stat
import sys
import tempfile

path = Path(sys.argv[1])
section, key, value = sys.argv[2:5]
if section == "Wayland" and path.parent.resolve().is_relative_to("/root"):
    sys.exit(f"Choose a desktop config directory outside /root (got {path.parent}).")
path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
if os.name == "posix":
    import fcntl

    # Serialize wizard edits through replacement without leaving a lock file.
    directory_fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    atexit.register(os.close, directory_fd)
    fcntl.flock(directory_fd, fcntl.LOCK_EX)

try:
    metadata = path.lstat()
except FileNotFoundError:
    metadata = None
if metadata is not None and not stat.S_ISREG(metadata.st_mode):
    sys.exit(f"Expected a regular config file at {path}. Edit it manually.")

def version(info):
    if info is None:
        return None
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)

original = path.read_bytes().decode("utf-8") if metadata is not None else ""
newline = "\r\n" if "\r\n" in original else "\n"
lines = original.splitlines(keepends=True)
header_pattern = re.compile(r"^\[([^\]]+)\]((?:\[[^\]]+\])*)\s*(?:[;#].*)?$")
headers = [
    (index, match) for index, line in enumerate(lines)
    if (match := header_pattern.fullmatch(line.strip()))
]
positions = [
    (index, match) for index, match in headers
    if match[1] == section and re.fullmatch(r"(?:\[\$[^\]]+\])*", match[2])
]
if len(positions) > 1:
    sys.exit(f"Multiple [{section}] sections in {path}. Merge them manually.")

def insert_line(index, line):
    if index and not lines[index - 1].endswith(("\n", "\r")):
        lines[index - 1] += newline
    lines.insert(index, line + newline)

setting = f"{key}={value}"
if positions:
    start, header = positions[0]
    end = next((index for index, _ in headers if index > start), len(lines))
    if "[$i]" in header[2]:
        sys.exit(f"[{section}] is immutable in {path}. Edit it manually.")
    key_pattern = re.compile(
        rf"^([ \t]*){re.escape(key.split('[')[0])}((?:\[\$[^\]]+\])*)"
        r"([ \t]*=[ \t]*)(.*)$"
    )
    matches = [
        (index, match) for index in range(start + 1, end)
        if (match := key_pattern.fullmatch(lines[index].rstrip("\r\n")))
    ]
    if len(matches) > 1:
        sys.exit(f"Multiple {key} entries in [{section}] in {path}. Merge them manually.")
    if matches:
        index, match = matches[0]
        if "[$i]" in match[2]:
            sys.exit(f"{key} is immutable in {path}. Edit it manually.")
        suffix = re.search(r"[ \t]+[;#].*$", match[4]) if path.name == "wsl.conf" else None
        ending = lines[index][len(lines[index].rstrip("\r\n")):]
        lines[index] = f"{match[1]}{key}{match[3]}{value}{suffix[0] if suffix else ''}{ending}"
    else:
        insert_line(start + 1, setting)
else:
    if lines and lines[-1].strip():
        insert_line(len(lines), "")
    insert_line(len(lines), f"[{section}]")
    insert_line(len(lines), setting)

updated = "".join(lines)
if updated == original:
    print(f"{path} already has [{section}] {setting}.")
    sys.exit(0)

fd, filename = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
temporary = Path(filename)
try:
    with os.fdopen(fd, "wb") as output:
        output.write(updated.encode("utf-8"))
        if os.name == "posix":
            if metadata and os.geteuid() == 0:
                os.fchown(output.fileno(), metadata.st_uid, metadata.st_gid)
            mode = stat.S_IMODE(metadata.st_mode) if metadata else (0o644 if path.name == "wsl.conf" else 0o600)
            os.fchmod(output.fileno(), mode)
        output.flush()
        os.fsync(output.fileno())
    try:
        latest = path.lstat()
    except FileNotFoundError:
        latest = None
    if version(latest) != version(metadata):
        sys.exit(f"{path} changed during setup. Retry the edit.")
    os.replace(temporary, path)
finally:
    temporary.unlink(missing_ok=True)
print(f"Updated [{section}] {setting} in {path}.")
PY
}

windows_user_hint() {
  printf 'To keep the existing WSL default login (including root workflows), set\n'
  printf '  [wsl]\n  user = "%s"\n' "$1"
  printf 'in %%APPDATA%%\\wsl-desktop-space\\config.toml on Windows instead.\n'
}

create_desktop_user() {
  local account=$1
  run_admin useradd --create-home --base-dir /home --shell /bin/bash --groups sudo \
    --key UID_MIN=1000 --key UID_MAX=65533 -- "$account" || return 1
  if ! run_admin passwd -- "$account"; then
    printf 'Set a password with passwd %q to use password-based sudo for this account.\n' "$account" >&2
  fi
}

main() {
  local dry_run=false requested_user='' uid username accounts candidate record
  local needs_selection=true desktop_user='' desktop_directory='' answer failed=0
  local name account_uid directory shell
  local fcitx_entry=/usr/share/applications/org.fcitx.Fcitx5.desktop
  local packages=(
    plasma-desktop plasma-workspace kwin-wayland xwayland
    dbus dbus-user-session kscreen libx11-6 libxfixes3 xauth
    fcitx5 fcitx5-chinese-addons fonts-noto-cjk
  )
  while (( $# )); do
    case "$1" in
      --dry-run) dry_run=true; shift ;;
      --desktop-user)
        if (( $# < 2 )) || ! valid_desktop_name "$2"; then
          printf '%s\n' '--desktop-user requires a non-root POSIX account name.' >&2
          return 2
        fi
        requested_user=$2
        shift 2
        ;;
      -h|--help) usage; return 0 ;;
      *) usage >&2; return 2 ;;
    esac
  done

  uid=$(id -u)
  username=$(id -un)
  accounts=$(getent passwd | normal_accounts)
  printf 'Ubuntu setup plan\nCurrent user: %s (UID %s)\n' "$username" "$uid"
  if [[ $uid == 0 ]]; then
    printf 'Root login detected. Plasma requires a non-root desktop user.\n'
  fi
  printf 'Available non-root desktop users (normal UID and login shell):\n'
  if [[ -n $accounts ]]; then
    while IFS=: read -r name account_uid directory shell; do
      printf '  %s (UID %s, home %s, shell %s)\n' "$name" "$account_uid" "$directory" "$shell"
    done <<<"$accounts"
  else
    printf '  None. The wizard can create a desktop user.\n'
  fi

  if [[ -n $requested_user ]]; then
    candidate=$requested_user
  elif [[ $uid != 0 && -n $(normal_account "$username") ]]; then
    candidate=$username
    needs_selection=false
  elif [[ -n $(normal_account wsldesk) || -z $accounts ]]; then
    candidate=wsldesk
  else
    candidate=${accounts%%:*}
  fi
  record=$(normal_account "$candidate") || record=''
  if [[ -n $record ]]; then
    IFS=: read -r desktop_user account_uid desktop_directory shell <<<"$record"
    printf '[1/7] Desktop user selection: %s (existing, home %s).\n' "$candidate" "$desktop_directory"
  elif getent passwd "$candidate" >/dev/null; then
    printf '[1/7] %s is unsuitable. Select a non-root normal user with a login shell.\n' "$candidate"
  else
    printf '[1/7] Use useradd to create %s with a home and sudo group membership, then set its password with passwd.\n' \
      "$candidate"
  fi
  if $needs_selection; then
    if [[ -z $requested_user ]]; then
      printf '  The interactive wizard accepts an existing desktop user or a new account name.\n'
    fi
  else
    printf '  The wizard uses the current desktop account automatically.\n'
  fi
  printf '[2/7] Atomically set [boot] systemd=true in /etc/wsl.conf.\n'
  printf '[3/7] Run loginctl enable-linger %q for the selected user.\n' "$candidate"
  printf '[4/7] Optionally set [user] default=%q in /etc/wsl.conf.\n' "$candidate"
  windows_user_hint "$candidate"
  printf '[5/7] Run apt-get update and apt-get install'
  printf ' %q' "${packages[@]}"
  printf '.\n'
  printf '  Also attempt apt-get install wl-clipboard for the optional command-line tools.\n'
  printf '  The clipboard bridge uses libX11.so.6,\n'
  printf '  libXfixes.so.3 and the Python ext_data_control_manager_v1 client.\n'
  printf '[6/7] Set [Wayland] InputMethod[$e]=%s in %s/.config/kwinrc.\n' \
    "$fcitx_entry" "${desktop_directory:-/home/$candidate}"
  printf '[7/7] Review session-scoped KDE shortcuts and XKB configuration (no persistent edit).\n'
  if $dry_run; then
    printf 'Dry run: no changes applied.\n'
    return 0
  fi
  if ! interactive_terminal; then
    printf 'Run in an interactive terminal to confirm edits, or use --dry-run.\n' >&2
    return 2
  fi
  if ! ubuntu_wsl; then
    printf 'Run this inside the target Ubuntu WSL distribution.\n' >&2
    return 2
  fi

  if $needs_selection; then
    desktop_user=''
    desktop_directory=''
    if [[ -z $requested_user ]]; then
      printf 'Desktop user [%s]: ' "$candidate" >&2
      read -r answer || answer=''
      candidate=${answer:-$candidate}
    fi
    if ! valid_desktop_name "$candidate"; then
      printf 'Invalid desktop user name. Skipping user-specific steps.\n' >&2
      failed=1
    else
      record=$(normal_account "$candidate") || record=''
      if [[ -n $record ]]; then
        if confirm "[1/7] Use existing desktop user $candidate?"; then
          IFS=: read -r desktop_user account_uid desktop_directory shell <<<"$record"
        fi
      elif getent passwd "$candidate" >/dev/null; then
        printf '%s is not an eligible desktop user. Skipping user-specific steps.\n' "$candidate" >&2
        failed=1
      elif confirm "[1/7] Create $candidate with a home and sudo group membership, and set its password?"; then
        if create_desktop_user "$candidate"; then
          record=$(normal_account "$candidate") || record=''
          if [[ -n $record ]]; then
            IFS=: read -r desktop_user account_uid desktop_directory shell <<<"$record"
          else
            printf 'The new account is not eligible. Check its UID, home and login shell.\n' >&2
            failed=1
          fi
        else
          printf 'Account creation failed. Check the useradd output and retry.\n' >&2
          failed=1
        fi
      fi
    fi
  fi

  if confirm '[2/7] Set [boot] systemd=true in /etc/wsl.conf?'; then
    if set_ini_key /etc/wsl.conf boot systemd true run_admin python3 -I; then
      printf 'If systemd was just enabled, save your work and run wsl --shutdown from Windows.\n'
    else
      failed=1
    fi
  fi
  if [[ -n $desktop_user ]]; then
    if confirm "[3/7] Run loginctl enable-linger $desktop_user?"; then
      if ! run_admin loginctl enable-linger "$desktop_user"; then
        printf 'Check systemd in WSL, then retry enable-linger after restarting the distro.\n' >&2
        failed=1
      fi
    fi
    windows_user_hint "$desktop_user"
    if confirm "[4/7] Set [user] default=$desktop_user in /etc/wsl.conf?"; then
      if set_ini_key /etc/wsl.conf user default "$desktop_user" run_admin python3 -I; then
        printf 'Restart WSL from Windows to apply the changed default login.\n'
      else
        failed=1
      fi
    fi
  else
    printf '[3/7] and [4/7] Skipped (no desktop user selected).\n'
  fi
  if confirm '[5/7] Run apt-get update and install the listed packages, including optional wl-clipboard?'; then
    if ! (run_admin apt-get update && run_admin apt-get install "${packages[@]}"); then
      printf 'Package installation failed. Check the apt output and retry.\n' >&2
      failed=1
    elif ! run_admin apt-get install wl-clipboard; then
      printf 'The optional wl-clipboard utility could not be installed.\n' >&2
    fi
  fi
  if [[ -n $desktop_user ]]; then
    if confirm "[6/7] Select the Fcitx 5 virtual keyboard in $desktop_directory/.config/kwinrc?"; then
      set_ini_key "$desktop_directory/.config/kwinrc" Wayland 'InputMethod[$e]' \
        "$fcitx_entry" run_desktop "$desktop_user" python3 -I || failed=1
    fi
  else
    printf '[6/7] Skipped (no desktop user selected).\n'
  fi
  if confirm '[7/7] Show the optional KDE shortcut and XKB setup hints?'; then
    printf 'wsldesk sets Alt+F19 and F24-to-Super in its private session configuration.\n'
    printf 'The agent uses XDG_CONFIG_DIRS and XKB_CONFIG_EXTRA_PATH for these overrides.\n'
    printf 'Existing KDE shortcut and keyboard configuration can be left as-is.\n'
  fi
  return "$failed"
}

if [[ ${BASH_SOURCE[0]:-$0} == "$0" ]]; then
  main "$@"
fi
