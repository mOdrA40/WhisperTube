#!/usr/bin/env bash

# The caller validates a complete staging directory before publishing it.
# Sibling renames stay on one filesystem; a failed publish restores the old tree.
activate_runtime() {
  local staged="$1" destination="$2" backup_dir backup
  if [[ "$(dirname "$staged")" != "$(dirname "$destination")" || ! -d "$staged" ]]; then
    echo "Runtime staging must be a sibling of its destination." >&2
    return 1
  fi
  backup_dir="$(mktemp -d "${destination}.backup.XXXXXX")" || return 1
  backup="$backup_dir/previous"
  if [[ -e "$destination" || -L "$destination" ]]; then
    if ! mv "$destination" "$backup"; then
      rmdir "$backup_dir"
      return 1
    fi
  fi
  if ! mv "$staged" "$destination"; then
    if [[ -e "$backup" || -L "$backup" ]]; then
      if [[ -e "$destination" || -L "$destination" ]] || ! mv "$backup" "$destination"; then
        echo "Runtime restore failed; previous runtime remains at $backup" >&2
        return 1
      fi
    fi
    rmdir "$backup_dir"
    return 1
  fi
  if ! rm -rf "$backup_dir"; then
    echo "Runtime active; old backup could not be removed: $backup" >&2
  fi
}
