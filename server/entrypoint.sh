#!/bin/sh
# Runs Prism as PUID:PGID (default 1000:1000) instead of root, so that downloads belong to a
# normal user of the host.
set -eu

[ "$(id -u)" = 0 ] || exec prism-server

uid=${PUID:-1000} gid=${PGID:-1000}
for dir in "$PRISM_DATA_DIR" "$PRISM_DOWNLOAD_DIR"; do
  # A folder that Docker made for a mount belongs to root. Others keep their owner.
  if [ "$uid" != 0 ] && [ "$(stat -c %u "$dir" 2> /dev/null)" = 0 ]; then
    chown "$uid:$gid" "$dir" || echo "cannot change the owner of $dir" >&2
  fi
done
exec setpriv --reuid "$uid" --regid "$gid" --clear-groups --no-new-privs prism-server
