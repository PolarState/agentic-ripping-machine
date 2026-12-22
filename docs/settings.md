# Settings audit (2026-12-18)

Every value in the code that a user might reasonably want different, and what happens to it. "Setting" means
a key in disc-ripper.toml (documented in config.example.toml), with an environment override where one exists
today. "Internal" means it stays in the code, and why.

## Already settings

| Setting | What |
|---|---|
| `paths.*` | images, library, library_out, runs, staging, scratch (Blu-ray unpack folder; empty = in the image folder), thediscdb |
| `library.sections`, `library.tv_sections` | section folders with roles (see below; `tv_sections` is the older form) |
| `tmdb.api_key`, `tmdb.api_key_file` | TMDb key |
| `agent.command`, `agent.env`, `agent.model`, `agent.timeout_s` | the ACP agent |
| `tools.workers` | OCR jobs in parallel |
| `drives.devices` | drives to watch |
| `notify.targets`, `notify.webhook_url` | notifications (events: capturing, capture_failed, filed, held, failed, resumed, archived) |
| `capture.*` | ddrescue passes and stop rules, Blu-ray repair rounds and window |

## Bug found: library sections are a setting, but nothing honours them

`library.sections` exists, yet filing (file.rs) writes to the literal folders `movies`, `kids_movies`, `tv`,
`kids_tv`; the `library_list` tool's schema lists those four names; library ops search `tv/` and `kids_tv/`. A
library laid out differently cannot work today. This belongs to the library layout work (dr-pt0): sections
get roles (movies, tv, and optional kids variants) instead of fixed names, and filing, tool schemas and
prompts read them.

*Fixed (dr-pt0, 2026-12-18).* Sections are `{ path, role }` (movies, kids_movies, tv, kids_tv, other); filing,
`library_list`'s schema, `library_order` and path checks read them, and `library.movie_pattern` /
`library.episode_pattern` name the files. `disc-ripper library setup` proposes all of it from the library. See
docs/library-layout.md.

## New settings

| Proposed setting | Default | Now in code | Why a user would change it |
|---|---|---|---|
| `library.kids_split` | true | always on | Many libraries have no separate kids sections |
| `library.kids_movie_certifications` | ["G", "PG"] | file.rs `KIDS_MOVIE_CERTS` | Other rating systems, or stricter/looser rules |
| `library.kids_tv_ratings` | ["TV-Y", "TV-Y7", "TV-G", "TV-PG"] | file.rs `KIDS_TV_RATINGS` | As above |
| `library.extras_folder` | "extras" | file.rs, library.rs | Plex wants e.g. `Featurettes`/`Extras`; Jellyfin takes `extras` |
| `library.movie_pattern`, `library.episode_pattern` | `{title}< ({year})>/{title}< ({year})>`, `{show}< ({show_year})>/Season {season:02}/{show_folder} - s{season:02}e{episode:02}< - {episode_title}>` | file.rs format strings | Naming schemes differ (Plex, Kodi, `S01E01` capitals). Done in dr-pt0 |
| `tmdb.region` | "US" | tmdb.rs, file.rs (US certification) | Certifications and release dates outside the US |
| `tmdb.language` | "en-US" | not sent (TMDb's default) | Episode names in another language |
| `filing.min_confidence` | 0.8 | file.rs `CONFIDENT` | Stricter (hold more) or looser (file more) |
| `filing.review` | true | always on | Turn the reviewer agent off (every low-confidence plan then waits for a person) |
| `agent.reviewer_model` | "" (= `agent.model`) | one model for both roles | A cheaper identifier and a stronger reviewer, or the reverse |
| `rip.min_title_s` | 120 | rip.rs `MIN_TITLE_S` | Keep short extras, or skip more of them |
| `capture.min_free_gb_dvd`, `capture.min_free_gb_bluray` | 20, 150 | capture.rs | Smaller disks; Blu-ray needs disc.iso + unpacked files + titles, about 3x the disc (a BD-50: about 150 GB); see below |
| `capture.eject` | true | always ejects | Slot-loading drives, or keep the disc in for a re-read |
| `capture.resume` | true | every insert starts a new capture | Always start a new image folder, even for a disc whose earlier capture left sectors unread |
| `capture.nav_check` | true | no check | A disc whose own NAV pack addresses are wrong (none seen in 10) could never be verified |
| `thediscdb.enabled` | true | always used when the index exists | Opt out of the TheDiscDB lookup |
| `thediscdb.update_hours` | 24 | nothing schedules `discdb update` in the Rust version | Keep the catalogue fresh without a cron job |
| `paths.prompts` | built in | env `DR_PROMPTS` | Custom prompts |
| `paths.makemkvcon` | "makemkvcon" | env `MAKEMKVCON` | MakeMKV installed elsewhere |
| `paths.ocr_models`, `paths.onnxruntime` | /usr/local/share/rapidocr, /usr/local/lib/libonnxruntime.so | env `DR_OCR_MODELS`, `ORT_DYLIB_PATH` | Non-container installs. When the defaults are missing, the copies in an earlier image's /opt/ocr Python venv are used; `watch` logs at start whether OCR can run |

## Retention (dr-ciu, 2026-12-18)

| Setting | Default | What |
|---|---|---|
| `retention.mode` | "never" | `never`, `after_filing` (deleted as soon as `process` files the disc), `after_days`, `archive` (moved to `archive_to`, below) |
| `retention.days` | 7 (`after_days`), 0 (`archive`) | for `after_days` and `archive`: days after filing (result.json `finished`) |
| `retention.archive_to` | unset | for `archive`: the folder images are moved into, e.g. "/archive" |

An image folder is deleted only if `<runs>/<capture>/result.json` says filed with no holds, its summary.json
says `last.unread_bytes` is 0 with no `last.errors`, and it is a real directory directly under `paths.images`.
Held, failed (no result.json), unfinished (no summary.json) and damaged captures are always kept. `watch`
sweeps every hour when the mode is not never (this also catches discs filed before the setting was on).
`disc-ripper retention` prints each image's verdict (JSON); `--apply` deletes. Each deletion is recorded in
`<runs>/<capture>/retention.json`. Only the image folder goes; the run folder stays.

### Archive (dr-5u0, 2026-12-20)

`mode = "archive"` keeps filed discs' images, on another disk. The same captures qualify as for deletion (filed,
no holds, clean finished capture, not in the queue, no command hooks pending or failed: see the next section). The move is:

1. copy the image folder into `<archive_to>/<capture>.partial`, fsyncing each file;
2. compare the size and sha256 of every file with the image (a mismatching file is copied once more, then the
   move fails), and remove anything in the copy the image does not have;
3. rename `<capture>.partial` to `<capture>`, rename the image to `images/.<capture>.archived`, delete that.

A restart at any point is picked up by the next run: a partial copy carries on (files already of the right size
are kept but still hashed), a copy renamed into place with the image still there is checked again before the
image goes (a copy that differs is left alone with an error, and the image kept), and a leftover
`.<capture>.archived` is deleted once its archived copy exists. Before copying, the archive's free space must
cover what is still to copy plus 1 GiB, or the move is refused (and tried again at the next hourly sweep).
`archive_to` must exist: a missing folder is taken for an unmounted share and refused, never created, so an
archive does not fill the container's own disk. One move per capture at a time (a lock in its run folder).

With `days = 0` the move runs right after filing, inside `process` (a Blu-ray is ~50 GB copied and read back
again; measured in the dev container, staging disk to the runs disk: 0.64 GB in 10.9 s, about 59 MB/s, so a
BD-50 takes about 14 minutes, longer on a network share); otherwise the hourly sweep does it. Each move is
recorded in `<runs>/<capture>/retention.json` (`archived`, `to`, `bytes`, `files`, `sha256` per file) and sent as
an `archived` notification. `disc-ripper retention` shows `would_archive` (and `would_fail` with the reason when
there is not enough room); `--apply` moves.

Destinations: `archive_to` is any path the container can write: a second disk, or an NFS or SMB share mounted on
the host (or as a compose volume with `driver_opts`) and passed in as a volume (compose.example.yaml has a
commented `/archive` volume). Remote targets that are not mounted, such as rsync over ssh, rclone to cloud
storage or a NAS API, are for command hooks on the `filed` event (dr-aro), not for retention.

## Command hooks (dr-aro, 2026-12-20)

`[[hooks]]` runs a program of the user's on notification events: `events` (names as for notify; empty: all but
`hook_failed`), `command` (argv, no shell; a relative program from the settings folder), `timeout_s` (3600).
The full description, the environment variables and an rsync-over-ssh and an rclone example are in
[hooks.md](hooks.md); the scripts are in `examples/hooks/`.

Retention and hooks: a capture whose hooks are still pending (`pending` in `<runs>/<capture>/hooks.json`), or
whose last run of any hook on any event failed (`keep_image`), keeps its image in every mode. `process` now
sends the `filed` notification before retention's after-filing step (it was after), so `filed` hooks are pending
when that step looks; once they succeed the hook thread runs the step again. `disc-ripper hooks run CAPTURE
[EVENT]` reruns a capture's hooks on its recorded event and clears the mark when they succeed.
`disc-ripper config check` validates hooks (program exists, is a file, executable by this user; event names;
timeout) and the notification targets' kinds and events.

## Internal, and why

| Value | Where | Why it stays in the code |
|---|---|---|
| Sector size 2048, CD-ROM ioctl numbers, UDF entry types | drive, ddrescue, udf | Facts of the hardware and formats |
| ACP/MCP protocol versions, tool server name `rip` | acp, mcp | Protocol; `rip` is in the agents' tool names and prompts |
| OCR thresholds (det 0.3, box 0.5, unclip 1.6, text score 0.5, line score 0.6), model file names | media/ocr.rs | Must equal RapidOCR's so results match what the prompts were tuned on; a different model would be a code change |
| Title-match threshold 0.88, chapter snap warning 30 s, title_text max 12 titles, scan max 24 frames / 1920 px | ops, tools | Tool behaviour the agent prompts rely on; tuned by regression runs, not per user |
| Play-all tolerance 3%, main-feature 60% of runtime | file.rs | Detection heuristics; a wrong value files a play-all as an extra, which a user would not know to tune |
| MakeMKV list timeout 120 s, IFO missed-title 60 min, no-feature 40 min | ops.rs | Protected-disc heuristics, tuned on real discs |
| discatt.dat wait 300 s, repair chunk 32 sectors, ddrescue check every 30 s, Blu-ray `--minlength=60` | capture, ddrescue | Mechanics; the strategy knobs are already in `capture.*` |
| Command timeouts (blkid 60 s, ffmpeg 60-900 s, HTTP 20 s, ACP requests) | various | Guards against hung tools, sized to the work |
| Drive poll every 10 s | pipeline | No user-visible effect |
| The regexes for MakeMKV messages | makemkv, rip | Parsing |

## Blu-ray space and failed decrypts (dr-sfe, 2026-12-19)

A Blu-ray capture holds three copies of the disc at once: disc.iso, the unpacked files (`.unpack`, removed
after the decrypt) and the decrypted titles/ (often more than the disc: playlists share streams; Mad Men S2 D3,
49.2 GB, came to about 58 GB of titles). `capture.min_free_gb_bluray` (150) covers that for a BD-50. The first
real-drive test lowered it to 100, the image disk filled during the decrypt, and MakeMKV failed 14 of 39 titles
("No space left on device", "Internal error - Operation result is incorrect (178)") while the capture still
exited 0.

Now:

- Before unpacking, the decrypt checks free space for the unpacked disc plus titles of about the disc's size
  (2 GB to spare), and again after MakeMKV lists the titles, against their sizes. It fails early with a message
  naming the folder, what it has free and what it needs.
- MakeMKV's write errors (`backup.write_errors`) fail the capture; they are not re-read, unlike content hash
  failures (which are the disc's and stay in `last.errors`).
- A failed decrypt is recorded in summary.json: `verified` false, `unverified` the reason (also first in
  `last.errors`, so retention keeps the image). `capture` and `finish` exit 1; `watch` notifies
  `capture_failed`, does not eject (a re-read is still possible) and does not process; `process` refuses the
  capture. `disc-ripper finish FOLDER [--device DEV]` decrypts it again once there is space.
- `paths.scratch` (env `DR_SCRATCH`) puts the unpacked disc elsewhere (`<scratch>/<capture>.unpack`), e.g. on
  staging when the image disk is small.

Only `watch` ejects (`capture.eject`); `disc-ripper capture DEVICE` leaves the disc in the drive.

## Failed captures in `watch` (dr-tte, 2026-12-19)

A capture that stops before it makes its image folder (drive not ready yet, size unreadable, less free space
than `capture.min_free_gb_*`, folder not creatable) has read and written nothing, so `watch` tries the same disc
again after 1, 5 and 30 minutes (internal: `CAPTURE_RETRY_WAITS` in src/pipeline.rs; the hourly retention sweep
may free space meanwhile), then gives up and ejects it (`capture.eject`) so whoever is at the drive sees it was
not taken. A capture that fails after making its folder is not retried (a retry reads the whole disc again into
a second folder) and the disc stays in, as above; eject and reinsert it to start a new capture. Every failure
is a `capture_failed` notification saying which of these happened.

Every notification is also written locally, whatever the targets: one line on stderr (`docker logs`) and the
same line appended to `<runs>/notify.log` (time, event, capture or device, message and holds).

## Resuming a partial capture, salvaging a partial DVD (dr-7le, 2026-12-20)

A disc inserted again, in either drive, whose earlier capture left sectors unread (same label, UUID and size in
disc.json; disc.iso and disc.map still there; unread bytes in the map, or no summary.json because the capture was
cut off) continues that capture instead of starting a new folder (`capture.resume`). ddrescue carries on with the
folder's map: pass 1 while anything is untried, then pass 2, under the same stop rules. summary.json gets another
entry in `runs` (with `resumed`: the rescued and unread bytes before it) and `last` is brought up to date; the
`capturing` notification names the folder it continues. Several candidates: the one that read most. A capture in
progress holds `.capture.lock` in its folder, so another drive never continues it at the same time. `watch` then
queues the folder again; the image is newer than the old identify.json, so the disc is identified again (dr-du4).

When MakeMKV lists no titles of a partial DVD image (seen: "Failed to open disc" on
LOGICAL_VOLUME_IDENTIFIER-20261220-1751, 60.8% read), the rip salvages it instead (src/salvage.rs): the title sets'
VOB files are located in the UDF filesystem, and each unbroken stretch of them the map marks read (at least 8 MiB)
is fed to `ffmpeg -c copy` (video and audio) as `salvaged_vtsNN_K.mkv`. VIDEO_TS.IFO gives each title's title set
and lsdvd its full length. Parts shorter than `rip.min_title_s` are dropped. rip.json gets `salvage` and each file
`salvaged` (recovered and full length); filing holds the disc as `partial_recovery` with the recovered length of
each title. A CSS-scrambled image is refused (ffmpeg cannot descramble). A salvaged rip is never reused: after the
capture is resumed the rip runs again. On that disc: 4266 s of title 1's 7068 s in 2.54 GB, in 4-8 s (by hand
with dd + ffmpeg: 4265 s).

## DVD images holding the wrong sectors (dr-06o, 2026-12-22)

A drive can return other sectors' data without an error; ddrescue then counts them as read. After a DVD capture
every NAV pack's own address is compared with where it lies (src/navcheck.rs, 7-14 s per image). Everything from
the last NAV pack in place to the next one in place around a misplaced one is marked untried (`?`) in disc.map and
read again with ddrescue, one ECC block at a time (`-c 16 -r <capture.retries>`), until nothing is misplaced, a
round leaves as much as before, or `capture.repair_rounds` is reached. summary.json gets `nav_check` in the run (NAV
packs, `misplaced` sector stretches, `rounds`) and `verified`. While any is left:

- `verified` is false, `unverified` the reason (also first in `last.errors`), and the stretches stay marked unread,
  so `last.unread_bytes` counts them; `capture` exits 1, `watch` notifies `capture_failed` and does not eject or
  process, and `process` refuses the capture.
- The disc inserted again, best in another drive, continues that capture (`capture.resume`) and reads only them.

`disc-ripper finish FOLDER` checks an image made before this existed (and marks its map); with `--device DEV` it
re-reads from that drive, after checking that it holds the same disc. `disc-ripper nav-check IMAGE` only reports.
Not seen: damage between two NAV packs (about 170 sectors) and in files without them (IFO, BUP).

## DVD titles MakeMKV skips (dr-7gc, dr-jua, 2026-12-22)

A DVD title MakeMKV skips ("navigation error", message 3015, or a feature-length title it does not list) is
ripped with ffmpeg's dvdvideo demuxer as `ffmpeg_title_NN.mkv` and checked against the IFO's length (2%, 10 s at
least). When ffmpeg stops short on the image, the title is read by its cells outside DVD navigation
(src/dvdcells.rs, `disc-ripper dvd-cells ISO TITLE DIR`): the IFOs give the title VOBs' place and the cells,
libdvdcss descrambles them into a scratch VIDEO_TS folder in the rip folder (VIDEO_TS.IFO's first-play program
jumping straight to the title, so a copy-protected disc's decoy title sets are never opened), and ffmpeg rips that
folder the same way; the folder is deleted after. On normal DVDs the two give byte-identical streams. The space
check counts such a title twice at DVD's top rate (the file and the folder). The cell reader checks every NAV
pack's own address: where the image holds other sectors' data, the title is not filed and rip.json's `failed`
names the disc sectors to read again and the title time they cover.

## Staging on the image disk (dr-dl8, 2026-12-20)

`paths.staging` can live on the same fast disk as `paths.images`, away from the library. A rip's temporary peak
(the titles MakeMKV writes: 5-10 GB for a DVD, 20-50 GB for a Blu-ray, more with a Blu-ray's unpack and decrypt
on the same disk, 50-150 GB at once) then lands on the disk built for it, and the library's disk only ever
receives finished files. In Docker that is two volumes on one host disk:

    - /mnt/fast/discs/images:/data/images
    - /mnt/fast/discs/staging:/data/staging
    - /srv/media:/data/library

The trade-off: filing is a copy instead of a rename. Same filesystem, a move is one rename(2) (instant, no
space). Across filesystems (rename gives EXDEV) each file is copied: about the rip's size read and written once,
at the slower disk's speed (59 MB/s in the dev container between two disks, the archive measurement above: a
30 GB Blu-ray film in about 9 minutes), and the library's disk needs room for it. How a move across filesystems
runs (src/file.rs `move_noreplace`):

1. the file is copied to `.NAME.partial` beside its destination (hidden, so Jellyfin or Plex never index a
   half-written file), synced, and its size compared with the source's;
2. it gets the source's permissions and modification time, then the destination's name with a rename that
   never replaces a file (RENAME_NOREPLACE; on a filesystem without it, a hard link; without that, a rename after
   checking the name is free), and the folder is synced;
3. only then is the staged file removed. A failed copy (disk full, I/O error) removes the `.partial` file and
   keeps the staged one; filing a second time copies again, over any `.partial` an interrupted run left.

Before it moves anything, filing checks the library's free space: plain moves from another filesystem need
their size, chapter splits (which write their parts into the library, beside a set of segments) twice the
source's, plus 1 GiB. Short of that filing stops before copying anything, with the space needed and free in
the error, instead of filling the library's disk halfway through a disc. Moves on the library's own filesystem
and moves already made need nothing.

Free-space checks look at the filesystem of the folder they write: a capture at `paths.images`
(`capture.min_free_gb_dvd`/`_bluray`), a Blu-ray decrypt at the image folder or `paths.scratch` (adding up the
needs on one filesystem), a rip at `paths.staging/<capture>` (`rip.min_free_gb`), filing at `paths.library_out`
(or `paths.library`). Each check reads the free space when its step starts, so with images and staging on one
disk a capture and a rip running at once (`watch` captures the next disc while the last one rips) both count
the same free space: give the shared disk room for a Blu-ray capture and a Blu-ray rip together (about 250 GB),
or raise `capture.min_free_gb_bluray` by a rip's size.

## Processing queue (dr-c6a, 2026-12-19)

| Setting | Default | What |
|---|---|---|
| `agent.concurrency` | 1 | agent sessions (identify, review) at once |
| `rip.concurrency` | 1 | MakeMKV rips (and Blu-ray decrypts still to do) at once |

`watch` captures a disc, ejects it and queues it; capture and eject never wait for the queue, so discs can go in
one after another while a slow agent works through them. Each queued capture has `<runs>/<capture>/queue.json`
with its state: queued, finishing (Blu-ray decrypt check), identifying, ripping, reviewing, filing, then done,
held or failed, with the time of every step and `waiting` while it waits for a slot. One pool of workers
(agent + rip concurrency + 1) takes captures in the order they were queued, and older captures get slots
first, so with both at 1 one disc is identified while another rips.

**A local model on CPU wants `agent.concurrency = 1`.** llama-server serves one session per slot (`-np`); more sessions than slots only share a slot or time out,
and every disc gets slower. Set it to the server's slot count at most; a cloud agent can take 2-4. Rips share one disk, so `rip.concurrency` above 1 rarely helps.

When `watch` starts, every capture left queued or mid-stage (an update, a crash, a host reboot) is queued again
in its old place and one `resumed` notification names them. The interrupted stage runs again: identify unless
identify.json exists, rip unless staging/<capture>/rip.json exists (both are written last), and filing skips
moves already made (the source is gone and the destination is there). A capture found mid-stage three times is
failed instead (it may be what crashes the container). Queued discs send no message of their own (capturing
already did).

`disc-ripper queue` lists what is waiting and what each is doing, how long it has been in that state and since
it was queued; `--all` includes finished ones, `--json` gives the entries. `disc-ripper queue add CAPTURE`
queues a capture again (a failed one, or one captured by hand); a running `watch` picks it up within seconds.
With `--reidentify` (also `disc-ripper process CAPTURE --reidentify`) the earlier identification is set aside
and the identifier runs again. It also runs again on its own when the identify.json it would reuse was made
while the image could not be read (a disc tool failed because the image was missing and none succeeded, so
the answer came from the label alone), is older than the image (disc.iso, or a Blu-ray's titles/index.json),
or carries an older `identifier_revision`. The identifier's earlier files go to
`<runs>/<capture>/stale-identify-<time>/` with the reason in reason.txt, and with them what was made from that
identification: the reviewer's files (review.reviewer.json and its logs), filing.json and result.json. The rip
(staging and rip.json) stays. Each review starts afresh as well: a reviewer's files from an earlier review go to
`stale-review-<time>/` before the reviewer runs, so its verdict is the one the pipeline reads.
Retention keeps every image whose capture is queued, identifying, ripping or reviewing, even if an earlier run
filed it.

## Discs TMDb does not list (dr-3o6, 2026-12-20)

Some discs the identifier can name from the disc itself are on neither TMDb nor TheDiscDB: PD_BRAHMS ("Let's
Have a Playdate with Brahms" (2007), a 21-minute kids' classical-music video) and Gaiam's "Flow Yoga for
Beginners" (2015, four practices; TMDb's same-named 2008 entry is another teacher's). The identifier answers
such a disc with `kind` movie, `title` and `year` as the disc gives them, no `tmdb_id`, and `unlisted`:
`searched` (each TMDb search and TheDiscDB's result), `rejected` (near candidates and why each is not this
disc), `kids` with `kids_evidence` (there is no certification to apply `kids_movie_certifications` to), and
`parts` (the main titles and their names, when there are several programmes).

| Setting | Default | What it does |
|---|---|---|
| `identify.file_unlisted` | false | Off: the disc is held `not_on_tmdb`, the hold naming the agent's title ("the agent identified the disc as Let's Have a Playdate with Brahms (2007) (movie), which TMDb does not list"). On: it is filed. |
| `identify.unlisted_min_confidence` | unset (= `filing.min_confidence`) | Below it the plan is held `low_confidence` and goes to the reviewer, which checks the title on screen, repeats the TMDb search, and checks the kids call and the part names. |
| `identify.unlisted_section` | "" | A section path from `library.sections` (any role, e.g. one with role `other`) to file such discs into; empty: `movies`, or `kids_movies` when the agent says it is for children (and `library.kids_split`). |

Filing, when on: the folder and main file come from `library.movie_pattern` without a TMDb id
(`kids_movies/Let's Have a Playdate with Brahms (2007)/Let's Have a Playdate with Brahms (2007).mkv`). Several
programmes go into the one folder as `<Title> - <part>.mkv` (`movies/Flow Yoga for Beginners (2015)/Flow Yoga for
Beginners - Ready & Go Flow.mkv` and three more). Jellyfin groups the files of a folder as versions of one film
only when every file name starts with the folder's name (`VideoListResolver.IsEligibleForMultiVersion`, checked
2026-12-20 on jellyfin master), and stacks them as one film only for `part1`/`cd1`-style names; `<Title> - <part>`
starts with neither, so each practice is its own item. Other titles go to the extras folder. A title that is the
same programme as a part (PD_BRAHMS titles 1 and 2 play the same VOBs) is discarded: the same length within 1 s,
MKV sizes within 0.02% (they were 226 bytes apart, 5 chapter marks against 1), and the same ffmpeg stream hashes
when the files are there to read. PD_BRAHMS title 5 has the same picture with other audio (0.27% smaller, another
audio hash) and is kept as an extra. An unlisted series is held `not_on_tmdb` even when on: without TMDb's episode
list there is nothing to name its episodes by.

result.json gets `"tmdb": null, "unlisted": true` (filed or held), and the `filed` notification says
"Filed <Title (Year)> (not on TMDb) into <folder>." Discs identified before this change were answered `unknown`
or refused; `disc-ripper queue add CAPTURE --reidentify` identifies them again.
