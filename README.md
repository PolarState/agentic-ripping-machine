# disc-ripper

Rip DVDs and Blu-rays into a Jellyfin or Plex library, with an AI agent deciding what each disc is and,
for TV, which episode each title holds.

Work in progress. Working today: the identifier. Given a stored disc image, an agent (Claude, Codex, Gemini or
any [Agent Client Protocol](https://agentclientprotocol.com) agent) looks at the disc with a fixed set of
tools (title list, frames, OCR and speech-to-text straight from the image, TMDb, TheDiscDB, the library's existing numbering)
and answers what the disc is and which episodes it holds. Imaging from the drive, ripping and filing are newer and less tested.

The only licence you bring is MakeMKV's (it is built from its published source when you build the image).

## Install

disc-ripper runs as one Docker container that watches an optical drive. You need Docker with Compose, a DVD
or Blu-ray drive, a TMDb API key (free) and a sign-in for an agent (a Claude subscription works).

1. **Build the image.** Building compiles MakeMKV from its published source, so it asks you to accept the
   [MakeMKV licence](https://www.makemkv.com/eula/):

       cp compose.example.yaml compose.yaml       # then edit the drive and the host paths in it
       docker compose build                       # passes --build-arg MAKEMKV_ACCEPT_EULA=yes

   Without Compose: `docker build --build-arg MAKEMKV_ACCEPT_EULA=yes -t disc-ripper .`
2. **Settings.** The container runs as uid 1000; the folders it writes must belong to it:

       mkdir -p config/home && sudo chown -R 1000:1000 config      # and the images, runs, staging,
                                                                    # thediscdb and library folders
       docker compose run --rm --entrypoint cat disc-ripper \
         /usr/local/share/doc/disc-ripper/config.example.toml > config/disc-ripper.toml

   Edit `config/disc-ripper.toml` (it is commented; see also [docs/settings.md](docs/settings.md)) and put your
   TMDb key in `config/tmdb_key`. `docker compose run --rm disc-ripper library setup` (after step 4) proposes the library's layout from what is
   already in it.
3. **MakeMKV key.** Put the free beta key or your purchased key in `config/home/.MakeMKV/settings.conf` as
   the line `app_Key = "..."`.
4. **Sign the agent in**, once, with its own vendor's login:

       docker compose run --rm --entrypoint claude disc-ripper auth login

5. **Start it and insert a disc:**

       docker compose up -d && docker compose logs -f

   Each disc is imaged, ejected, identified, ripped and filed into the library; a disc the agent is unsure
   of is held in staging for review.

   Only the watcher ejects (`capture.eject`); `disc-ripper capture DEVICE` run by hand leaves the disc in the
   drive. A Blu-ray needs about three times the disc's size free while it is decrypted (`capture.min_free_gb_bluray`,
   150 GB for a BD-50); a capture whose decrypt fails (e.g. the disk filled) is marked not verified, is not
   ejected or processed, and `capture`/`finish` exit non-zero (see [docs/settings.md](docs/settings.md)). The same goes for a DVD image in which the drive
   returned other sectors' data: insert the disc again, in another drive if you have one.

**Disks.** Images and staging take the temporary space (a Blu-ray: ~50 GB of image, up to 150 GB while it is
decrypted and ripped); the library only receives finished files. You can put images and staging on one fast
disk and the library on another: filing then copies each file across (checked, never over an existing file,
the library's free space checked first) instead of renaming it, which takes minutes per disc. See
[docs/settings.md](docs/settings.md), "Staging on the image disk".

The drive is passed through as two device nodes: the block device (`/dev/sr0`) and its SCSI generic node,
which MakeMKV needs (`ls /sys/block/sr0/device/scsi_generic/`). The compose file explains both, and the
volumes. The image holds no credentials and needs no environment variables: OCR (ONNX Runtime and the
PaddleOCR models), speech-to-text (whisper.cpp and its base model), the prompts and the tools are built in, and TheDiscDB's catalogue is cloned into
`/data/thediscdb` when the watcher starts.

Single commands run the same way, e.g. `docker compose run --rm disc-ripper identify <IMAGE-FOLDER>`;
`docker compose run --rm disc-ripper --help` lists them.

## How it fits together

One Rust binary, `disc-ripper` (subcommands in `src/main.rs`):

- capture (`capture.rs`, `ddrescue.rs`, `drive.rs`, `udf.rs`) images the disc; Blu-rays are decrypted
  offline from the image with MakeMKV.
- identify (`identify.rs`) starts an agent run: system prompt `prompts/identifier.md`, one user prompt.
  `acp.rs` is the ACP client: it starts the configured agent, gives it our tool server and the system
  prompt, turns its own tools off where it can, and refuses any tool call that is not ours.
- `disc-ripper mcp-server` (`mcp.rs`) is the tool server (MCP over stdio) the agent starts; `tools.rs`
  holds the tool definitions and the checks on the agent's answers; `ops.rs` and `media.rs` do the work.
- rip (`rip.rs`, `makemkv.rs`) and file (`file.rs`, `layout.rs`) put the titles into the library.
- Answers land in the run folder: `identify.json`, and `episodes.json` for a series.

This project never handles anyone's AI subscription credentials: each agent signs in with its own vendor's
login, in the container, and keeps its own credentials.

## Licence

Apache License 2.0; see LICENSE. MakeMKV is not included: each user brings their own MakeMKV licence or beta key.
