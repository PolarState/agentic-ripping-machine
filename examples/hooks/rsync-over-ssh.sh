#!/bin/sh
# disc-ripper command hook: copy a filed disc's image (and, optionally, its library files) to another machine
# with rsync over ssh. Settings (/config/disc-ripper.toml):
#
#   [[hooks]]
#   events = ["filed"]
#   command = ["hooks/rsync-over-ssh.sh", "backup@nas.example.org:/volume1/disc-images"]
#   timeout_s = 7200
#
# Put this file at /config/hooks/rsync-over-ssh.sh and `chmod +x` it. ssh runs as the container's user, whose
# home is /config/home: put a key without a passphrase in /config/home/.ssh/id_ed25519 (ssh-keygen -t ed25519),
# add its .pub to the remote user's authorized_keys, and accept the host key once:
#   docker exec -it disc-ripper ssh backup@nas.example.org true
# A non-zero exit (rsync could not connect, the copy failed) sends a hook_failed notification and retention keeps
# the image; once fixed, run it again with: disc-ripper hooks run CAPTURE
set -eu

dest="${1:?usage: rsync-over-ssh.sh USER@HOST:/path [library]}"
[ -n "${DR_CAPTURE:-}" ] || { echo "no capture in this event (${DR_EVENT:-?})" >&2; exit 0; }

if [ -d "$DR_IMAGE_DIR" ]; then
    # --partial keeps a half-sent file so a retry carries on; the trailing slash copies the folder's contents.
    rsync -a --partial --info=stats1 -e "ssh -o BatchMode=yes" "$DR_IMAGE_DIR/" "$dest/$DR_CAPTURE/"
else
    echo "image $DR_IMAGE_DIR is gone (retention already removed it?)" >&2
    exit 1
fi

# With a second argument "library", copy the files filed into the library too (full paths, one per line in
# DR_FILED_PATHS), keeping their place under the library root (DR_LIBRARY): <dest>/library/movies/Heat (1995)/...
if [ "${2:-}" = library ] && [ -n "${DR_FILED_PATHS:-}" ]; then
    printf '%s\n' "$DR_FILED_PATHS" | sed "s|^$DR_LIBRARY/||" \
        | rsync -a --partial --files-from=- -e "ssh -o BatchMode=yes" "$DR_LIBRARY/" "$dest/library/"
fi
echo "copied $DR_CAPTURE to $dest"
