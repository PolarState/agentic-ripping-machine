#!/bin/sh
# disc-ripper command hook: upload a filed disc's image to cloud storage (S3, B2, Google Drive, ... anything
# rclone supports) and check the upload. Settings (/config/disc-ripper.toml):
#
#   [[hooks]]
#   events = ["filed"]
#   command = ["hooks/rclone.sh", "b2:my-disc-images"]
#   timeout_s = 14400
#
# Put this file at /config/hooks/rclone.sh and `chmod +x` it. rclone reads its remotes from the container user's
# home, /config/home/.config/rclone/rclone.conf; make one with:
#   docker exec -it disc-ripper rclone config
# A non-zero exit sends a hook_failed notification and retention keeps the image; run it again with
# `disc-ripper hooks run CAPTURE` once fixed. With [retention] mode = "after_filing", the image is deleted only
# after this hook has succeeded, so this is a way to move images off-site.
set -eu

remote="${1:?usage: rclone.sh REMOTE:path}"
[ -n "${DR_CAPTURE:-}" ] || { echo "no capture in this event (${DR_EVENT:-?})" >&2; exit 0; }
[ -d "$DR_IMAGE_DIR" ] || { echo "image $DR_IMAGE_DIR is gone" >&2; exit 1; }

# copy never deletes on the remote; --checksum compares hashes where the backend has them, sizes otherwise.
rclone copy --checksum --stats-one-line --stats 0 "$DR_IMAGE_DIR" "$remote/$DR_CAPTURE"
# Read back: every file present with the same size (and hash, where the backend supports it).
rclone check --one-way "$DR_IMAGE_DIR" "$remote/$DR_CAPTURE"
echo "uploaded $DR_CAPTURE to $remote"
