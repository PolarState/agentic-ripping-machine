# Command hooks

A command hook runs a program of yours whenever something happens to a disc: copy a filed disc's image to a NAS
over ssh, upload it to cloud storage, tell a media server to rescan, write a line into your own log. Hooks get the
same events as the notification targets (`capturing`, `capture_failed`, `filed`, `held`, `failed`, `resumed`,
`archived`, `hook_failed`).

## An example, start to finish

Copy every filed disc's image to a NAS with rsync over ssh. In `/config/disc-ripper.toml`:

```toml
[[hooks]]
events = ["filed"]
command = ["hooks/rsync-over-ssh.sh", "backup@nas.example.org:/volume1/disc-images"]
timeout_s = 7200
```

Put [examples/hooks/rsync-over-ssh.sh](../examples/hooks/rsync-over-ssh.sh) at `/config/hooks/rsync-over-ssh.sh`
and make it executable (`chmod +x`). The container's user has `/config/home` as its home, so its ssh key goes in
`/config/home/.ssh/`: make one with `docker exec -it disc-ripper ssh-keygen -t ed25519 -N ""`, add the `.pub` to the
NAS user's `authorized_keys`, and accept the host key once with `docker exec -it disc-ripper ssh
backup@nas.example.org true`. Then check the settings:

```
$ docker exec disc-ripper disc-ripper config check
settings: /config/disc-ripper.toml
hooks: 1
ok
```

When the next disc is filed, the hook runs with the event on stdin and `DR_IMAGE_DIR=/data/images/HEAT-20261220-0101`
(and the rest, below) in its environment, and its result goes into `/data/runs/HEAT-20261220-0101/hooks.json`:

```json
{
  "runs": [
    {
      "event": "filed",
      "command": ["hooks/rsync-over-ssh.sh", "backup@nas.example.org:/volume1/disc-images"],
      "started": "2026-12-20T10:00:00+00:00",
      "duration_s": 412.7,
      "exit_code": 0,
      "timed_out": false,
      "ok": true,
      "stderr_tail": "",
      "stdout_tail": "...copied HEAT-20261220-0101 to backup@nas.example.org:/volume1/disc-images"
    }
  ],
  "pending": [],
  "keep_image": false,
  "failed_events": [],
  "events": { "filed": { "event": "filed", "capture": "HEAT-20261220-0101", "...": "..." } }
}
```

If the NAS is down, rsync exits non-zero: you get a `hook_failed` notification naming the hook, its exit code
and the last line of its stderr, and retention keeps the image. Once the NAS is back,
`docker exec disc-ripper disc-ripper hooks run HEAT-20261220-0101` runs the hooks again on the recorded event; when
they succeed the image is released to retention (with `mode = "after_filing"` it is deleted right then). So
`after_filing` plus this hook moves images off-site without ever deleting one that was not copied.

[examples/hooks/rclone.sh](../examples/hooks/rclone.sh) does the same to any cloud storage rclone supports (set the
remote up with `docker exec -it disc-ripper rclone config`), and checks the upload with `rclone check`. The image
has rsync 3.5.0, OpenSSH 10.0 and rclone 1.60.1 (Debian trixie's packages). That rclone is from 2022: backends
or flags added since are missing, so check `rclone help backends` in the container before relying on one.

## Settings

| Key | Default | What |
|---|---|---|
| `events` | `[]` | event names the hook runs on; empty: every event except `hook_failed` (a hook gets `hook_failed` only by naming it, so a hook that always fails cannot feed itself) |
| `command` | — | the program and its arguments, run directly, not through a shell. An absolute path is used as it is; a relative path (`hooks/x.sh`), or a name of a file in the settings folder, is taken from the settings folder (`/config`); any other bare name (`curl`) is looked up on PATH. Want a shell? `["/bin/sh", "-c", "..."]` |
| `timeout_s` | 3600 | after this long the hook's whole process group gets SIGTERM, then SIGKILL 10 s later; counts as a failure |

Any number of `[[hooks]]`. They run in the order of the settings file.

## What a hook gets

**stdin**: the event as JSON, exactly what a `webhook` notification target is sent (keys `event`, `time`, `text`,
and when known `capture`, `device`, `identity` {kind, title, year, season, confidence}, `folder`, `holds` [{kind,
message, title, details}], `run_dir`, `filed_paths`). A hook may ignore it.

**Environment** (an unknown value is empty), for scripts that do not parse JSON (the same idea as Sonarr's and
Radarr's Custom Script):

| Variable | Value |
|---|---|
| `DR_EVENT` | the event name |
| `DR_CAPTURE` | the capture's name, e.g. `HEAT-20261220-0101` (empty for `capturing`, `capture_failed`, `resumed`) |
| `DR_IMAGE_DIR` | `<paths.images>/<capture>`, the disc image folder |
| `DR_RUN_DIR` | `<paths.runs>/<capture>`, the run folder (identify.json, filing.json, result.json, hooks.json) |
| `DR_STAGING_DIR` | `<paths.staging>/<capture>`, the rips before filing |
| `DR_TITLE`, `DR_YEAR`, `DR_KIND`, `DR_SEASON` | the identity: title, year, `movie` or `series`, season number |
| `DR_LIBRARY` | the library root filing writes into (`paths.library_out`, else `paths.library`) |
| `DR_FOLDER` | the film's or show's folder, relative to `DR_LIBRARY` |
| `DR_FILED_PATHS` | `filed`: every file written into the library, full paths, one per line |
| `DR_HOLD_KINDS` | `held`: the hold kinds, comma-separated (`low_confidence,already_exists`) |
| `DR_DEVICE` | the drive, for capture events |
| `DR_TEXT` | the one-line summary the chat notifications show |
| `DR_TIME` | when the event happened (RFC 3339) |

The hook runs inside the container as disc-ripper's own user, with `/config` as its working directory and the
container's environment plus the above.

## When hooks run

After the event, on a thread of their own: one hook at a time, events in the order they happened. Capture,
eject and the processing queue never wait for a hook (a disc can be captured while an hour-long upload runs).
`disc-ripper process` run by hand waits for its hooks before it exits.

Each event a hook still has to run on is written into the capture's `hooks.json` as `pending` first. While an
event is pending, retention keeps the capture's image; after the hooks of a `filed` event succeed, retention's
after-filing step runs again (so `after_filing` deletes, or `archive` with `days = 0` moves, only once your hooks
have had the image). If disc-ripper stops while hooks are pending, `watch` runs them again when it starts: write
hooks that can run twice (rsync and `rclone copy` can).

## Results and failures

Every run is recorded in `<runs>/<capture>/hooks.json` (`<runs>/hooks.json` for events with no capture): event,
command, start, `duration_s`, `exit_code` (or `signal`), `timed_out`, the last 2000 characters of stderr
(`stderr_tail`) and stdout, and `ok`. A line per run goes to the log (`docker logs`, `<runs>/notify.log`).

A run that exits non-zero, times out, is killed or cannot start:

- sends a `hook_failed` notification (to the notification targets, and to hooks that name `hook_failed`);
- marks the capture (`keep_image: true`, `failed_events`), and retention keeps its image whatever the mode
  until the hook's next run on that event succeeds: `disc-ripper hooks run CAPTURE [EVENT]` (EVENT defaults to
  `filed`) runs every hook that wants EVENT again on the event recorded in hooks.json.

## Checking

`disc-ripper config check` loads the settings and reports, for each hook, a command that is empty, a program
that is not there or not executable by the container's user, an unknown event name, or a zero timeout (and for
the notification targets, unknown kinds and event names). It exits 1 when anything is wrong.
