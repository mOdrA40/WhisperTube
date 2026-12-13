#!/usr/bin/env bash

with_runtime_lock() (
  local destination="$1" guard="${1}.activation-guard" backup_dir=""
  shift
  if [[ -L "$guard" || ( -e "$guard" && ! -f "$guard" ) ]]; then
    echo "File pengunci runtime tidak valid: $guard" >&2
    return 1
  fi
  # Keep the same inode across setup runs. The OS releases the lock when the
  # last process using this descriptor exits, including after SIGKILL.
  exec 9>>"$guard" || return 1
  if ! perl -MFcntl=:flock -e '
    open(my $guard, ">&=9") or die "File pengunci: $!\n";
    flock($guard, LOCK_EX | LOCK_NB) or die "Lock runtime: $!\n";
  '; then
    echo "Tidak dapat mengunci runtime $destination ($guard)." >&2
    return 1
  fi
  trap 'finish_runtime_transaction "$?" "$destination" "$backup_dir"' EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  recover_runtime_before_work "$destination" || return 1
  "$@"
)

stage_runtime_set() {
  local destination="$1"
  mkdir -p "$(dirname "$destination")" || return 1
  with_runtime_lock "$destination" prepare_runtime_stage "$@"
}

validate_runtime_inventory() {
  local directory="$1" extra_backend="${2:-}" entry
  if [[ -L "$directory" ]] ||
    { [[ -e "$directory" ]] && [[ ! -d "$directory" || ! -r "$directory" || ! -x "$directory" ]]; }; then
    echo "Lokasi runtime harus berupa direktori biasa yang dapat dibaca: $directory" >&2
    return 1
  fi
  for entry in "$directory"/* "$directory"/.[!.]* "$directory"/..?*; do
    [[ -e "$entry" || -L "$entry" ]] || continue
    case "${entry##*/}" in
      .gitkeep|yt-dlp|ffmpeg|.ffmpeg-pin|qjs)
        if [[ -f "$entry" && ! -L "$entry" ]]; then continue; fi ;;
      .quickjs-pin)
        if [[ "$extra_backend" == metal && -f "$entry" && ! -L "$entry" ]]; then continue; fi ;;
      cpu|"$extra_backend")
        if [[ -d "$entry" && ! -L "$entry" ]]; then continue; fi ;;
      *) echo "Runtime memiliki entri di luar daftar setup: $entry" >&2; return 1 ;;
    esac
    echo "Tipe entri runtime tidak sesuai dengan daftar setup: $entry" >&2
    return 1
  done
}

prepare_runtime_stage() {
  local destination="$1" staged
  preserve_legacy_runtime_entries "$destination" "${2:-}" || return 1
  validate_runtime_inventory "$@" || return 1
  staged="$(mktemp -d "${destination}.staging.XXXXXX")" || return 1
  if ! chmod 755 "$staged" ||
    { [[ -f "$destination/.gitkeep" ]] && ! cp -p "$destination/.gitkeep" "$staged/.gitkeep"; }; then
    rm -f "$staged/.gitkeep"
    rmdir "$staged" || true
    return 1
  fi
  printf '%s\n' "$staged"
}

rename_runtime_entry() {
  # Direct rename has no directory-nesting fallback, even if the target
  # appears between checking it and publishing the stage.
  node -e '
    const fs = require("node:fs");
    const [source, target] = process.argv.slice(1);
    try {
      if (fs.lstatSync(target, { throwIfNoEntry: false })) {
        throw new Error(`Target runtime sudah ada: ${target}`);
      }
      fs.renameSync(source, target);
    } catch (error) {
      console.error(error.message);
      process.exitCode = 1;
    }
  ' -- "$1" "$2"
}

preserve_legacy_runtime_entries() {
  local destination="$1" extra_backend="$2" entry name recovery="" backend active restore child
  if [[ -L "$destination" || ! -d "$destination" || ! -r "$destination" || ! -x "$destination" ]]; then
    return 0
  fi
  local -a entries=("$destination"/.yt-dlp.tmp "$destination"/.{ffmpeg,cpu,metal}-staging.??????)
  # Older setup renamed each backend to <backend>.backup.<id>/previous.
  for backend in cpu ${extra_backend:+"$extra_backend"}; do
    active="$destination/$backend"
    restore=""
    for entry in "$active".backup.??????; do
      [[ ! -L "$entry" && -d "$entry" && "${entry##*.}" =~ ^[a-zA-Z0-9]{6}$ ]] || continue
      child="$entry/previous"
      if [[ -L "$child" || ( -e "$child" && ! -d "$child" ) ]]; then
        continue
      fi
      if [[ -d "$child" && ! -e "$active" && ! -L "$active" ]]; then
        if [[ -n "$restore" ]]; then
          echo "Beberapa backup runtime lama ditemukan untuk $active: $restore dan $entry." >&2
          return 1
        fi
        restore="$entry"
      fi
      entries+=("$entry")
    done
    if [[ -n "$restore" ]]; then
      restore_runtime_backup "$restore" "$active" || return 1
    fi
  done
  # Preserve remaining backups and unfinished stages outside the bundle tree.
  for entry in "${entries[@]}"; do
    [[ ! -L "$entry" ]] || continue
    name="${entry##*/}"
    if [[ "$name" != .yt-dlp.tmp && ! "${name##*.}" =~ ^[a-zA-Z0-9]{6}$ ]]; then
      continue
    fi
    case "$name" in
      .yt-dlp.tmp|.ffmpeg-staging.*) [[ -f "$entry" ]] || continue ;;
      .cpu-staging.*) [[ -d "$entry" ]] || continue ;;
      .metal-staging.*) [[ "$extra_backend" == metal && -d "$entry" ]] || continue ;;
    esac
    if [[ -z "$recovery" ]]; then
      recovery="$(mktemp -d "${destination}.legacy-staging.XXXXXX")" || return 1
      echo "Folder pemulihan staging lama: $recovery" >&2
    fi
    rename_runtime_entry "$entry" "$recovery/$name" || return 1
  done
}

restore_runtime_backup() {
  local backup_dir="$1" destination="$2" backup="$1/previous"
  if [[ -L "$backup_dir" || -L "$backup" || ! -d "$backup" ]]; then
    echo "Backup runtime bukan direktori biasa: $backup" >&2
    return 1
  fi
  rename_runtime_entry "$backup" "$destination" || return 1
  echo "Runtime sebelumnya dipulihkan di $destination." >&2
}

recover_runtime_before_work() {
  local destination="$1" pending="${1}.backup.pending" legacy_lock="${1}.activation-lock"
  local backup_dir="" candidate
  if [[ ! -e "$destination" && ! -L "$destination" ]]; then
    if [[ -e "$pending/previous" || -L "$pending/previous" ]]; then
      backup_dir="$pending"
    elif [[ -d "$legacy_lock" && ! -L "$legacy_lock" ]]; then
      for candidate in "$destination".backup.??????; do
        [[ -e "$candidate/previous" || -L "$candidate/previous" ]] || continue
        if [[ -n "$backup_dir" ]]; then
          echo "Beberapa backup runtime lama ditemukan untuk $destination: $backup_dir dan $candidate." >&2
          return 1
        fi
        backup_dir="$candidate"
      done
    fi
    if [[ -n "$backup_dir" ]]; then
      restore_runtime_backup "$backup_dir" "$destination" || return 1
      rmdir "$backup_dir" || echo "Folder backup kosong belum dapat dihapus: $backup_dir" >&2
    fi
  fi
  # Older setup used an empty directory as its lock and left no owner record.
  if [[ -d "$legacy_lock" && ! -L "$legacy_lock" ]]; then
    rmdir "$legacy_lock" || return 1
  fi
}

finish_runtime_transaction() {
  local status="$1" destination="$2" backup_dir="$3" backup="$3/previous"
  # Keep the lock until recovery finishes, even if another signal arrives.
  trap '' HUP INT TERM
  if [[ -n "$backup_dir" && -d "$backup_dir" ]]; then
    if [[ -e "$backup" || -L "$backup" ]]; then
      if [[ ! -e "$destination" && ! -L "$destination" ]]; then
        if ! restore_runtime_backup "$backup_dir" "$destination"; then
          echo "Runtime restore failed; previous runtime remains at $backup" >&2
        fi
      elif (( status != 0 )); then
        echo "Activation interrupted or failed; previous runtime remains at $backup" >&2
      fi
    fi
    if [[ ! -e "$backup" && ! -L "$backup" ]]; then
      rmdir "$backup_dir" || echo "Folder backup kosong belum dapat dihapus: $backup_dir" >&2
    fi
  fi
}

# The caller validates a complete staging directory before publishing it.
# Sibling renames stay on one filesystem; a failed publish restores the old tree.
activate_runtime() {
  local staged="$1" destination="$2" extra_backend="${3:-}"
  if [[ "$(dirname "$staged")" != "$(dirname "$destination")" || ! -d "$staged" ]]; then
    echo "Runtime staging must be a sibling of its destination." >&2
    return 1
  fi
  with_runtime_lock "$destination" publish_runtime_stage "$staged" "$destination" "$extra_backend"
}

publish_runtime_stage() {
  local staged="$1" destination="$2" extra_backend="$3" pending="$2.backup.pending" backup retained
  if [[ -e "$pending" || -L "$pending" ]]; then
    if [[ -L "$pending" || ! -d "$pending" ]]; then
      echo "Folder backup runtime tidak valid: $pending" >&2
      return 1
    fi
    if [[ -e "$pending/previous" || -L "$pending/previous" ]]; then
      # The active runtime already exists. Keep the interrupted backup apart
      # from the backup of the transaction about to start.
      retained="$(mktemp -d "${destination}.backup.XXXXXX")" || return 1
      rename_runtime_entry "$pending/previous" "$retained/previous" || return 1
    fi
    rmdir "$pending" || return 1
  fi
  # Store the path in the lock owner's scope for its EXIT trap.
  mkdir "$pending" || return 1
  backup_dir="$pending"
  backup="$backup_dir/previous"
  if [[ -e "$destination" || -L "$destination" ]]; then
    rename_runtime_entry "$destination" "$backup" || return 1
  fi
  rename_runtime_entry "$staged" "$destination" || return 1
  if [[ -e "$backup" || -L "$backup" ]]; then
    if ! validate_runtime_inventory "$backup" "$extra_backend" || ! rm -rf "$backup"; then
      echo "Runtime active; old backup retained at $backup" >&2
    fi
  fi
}
