# DVD menus

The `menus` tool reads a DVD disc image's own menus: every menu page as a picture with its buttons outlined and
numbered, the text on the page, and where each button goes. The menus carry the disc's names for its extras and
episodes ("Making of …", "Deleted Scenes") and say which button plays which title, which the titles' own opening
frames often do not.

![Clone Wars S2 disc 4, episodes page](dvd-menus/clone-wars-s2d4-episodes.jpg)

On Star Wars: The Clone Wars season 2 disc 4 (above), page 2's buttons 1-6 play titles 3-8 (episodes 17-22) and
page 3's buttons play titles 9 and 10 (the extras). The tool's `buttons_by_title` puts that together:

```json
{"dvd_title": 3, "buttons": [{"page": 2, "button": 1, "length_s": 1353, "text": "BOUNTY HUNTERS"}]},
{"dvd_title": 9, "buttons": [{"page": 3, "button": 1, "length_s": 932, "text": "ATTACK OF THE ZILLO BEAST"}]},
{"dvd_title": 10, "buttons": [{"page": 3, "button": 2, "length_s": 104}]}
```

Title 10 has no text: its button is a hidden one, Obi-Wan's lightsaber hilt on the special features page (an
easter egg). The picture shows it outlined.

## Calling it

As a tool op: `{"op": "menus", "args": {"capture": "STARWARS_CLONE_WARS_S2_DISC_4-20261218-0215"}}`. Optional
args: `pages` (draw and read only these pages), `width` (picture width, default 640 px), `images: false` and
`ocr: false` (just the page map; fast). Each drawn page comes back with `image_jpeg_b64`; in an agent run the
`menus` tool saves each picture as `images/<role>-<seq>-menu-NN.jpg` and shows it after the JSON. The tool is
defined in `src/tools.rs` and given to the identifier and the reviewer (dr-kpn.2).

On the command line (in the container):

```
disc-ripper menus show CAPTURE OUTDIR         pages as OUTDIR/page-NN.jpg, the JSON as OUTDIR/menus.json
disc-ripper menus map ISO|FILE.fixture        the page map as text, one line a button
disc-ripper menus dump ISO|FILE.fixture [DOM] the title table and every PGC's commands, e.g. DOM "VTSM 2"
disc-ripper menus fixture ISO OUT.fixture     the IFOs and NAV packs the map reads (test fixtures)
```

`map`, `dump` and `fixture` on an ISO read the CSS key cache from `DVDCSS_CACHE` (copy the capture's `dvdcss/`
somewhere writable first); `show` and the op use the capture's cache themselves.

### What a result holds

Per page: `where` (domain, VOB, PGC, cell), `menu` (root, title, chapter, audio, subpicture, angle when the page
is that menu's entry), `reached_from` (the disc's start, a menu key, or "page N button M"), `motion`, `text` (every
line read), and per button `rect` (in the coded 720-wide picture), `text` (lines inside the rectangle) or
`text_beside` (the nearest lines on the button's row, for buttons that are only a marker or a thumbnail),
`command` (decoded), and `target`:

- `{"dvd_title": N, "chapter": C, "pgc": P, "length_s": S, "angle": A}`: N is the title number disc_titles and
  MakeMKV use. `chapter` appears when it is not 1. `pgc` and its `length_s` appear when the title is made of
  several PGCs: MakeMKV lists each PGC as an entry of its own, all with the same `dvd_title` (Die Another Day
  disc 2's title 2 is eight MakeMKV entries), so the length picks the entry. `angle` appears for a multi-angle
  title (MakeMKV lists one entry per angle).
- `{"page": N}`: another menu page.
- `{"menu_video": "VMGM PGC 3", "length_s": 200}`: video kept in the menu domain. MakeMKV rips titles only, so
  this video is not in disc_titles at all (Gattaca's six lost scenes, below).
- `{"exit": true}`, or `{"unresolved": "<why>"}`.
- `via`: the commands and PGCs passed through on the way; `then`: what plays next when the target is played
  through (the film after a short intro title, the title after a menu video).

Top level: `titles` (the IFO's title table, with `pgcs` for multi-PGC titles and `angles`), `buttons_by_title`,
`galleries` (below), `menu_languages` (when a menu has several language units), `notes`, `seconds`.

## How it works

1. **Reading.** libdvdread (`libdvdread.so.8`, in the image already for lsdvd) is loaded at run time in a child
   process, `disc-ripper menus serve ISO`, which answers requests for IFOs and menu VOB sectors over a pipe.
   libdvdcss descrambles CSS with the capture's key cache (a scratch copy of `dvdcss/`, as `scan` does); it takes
   the cache from its environment, which the MCP server's threads cannot safely change, hence the child. No new
   dependency.
2. **IFOs** (`src/menus/ifo.rs`): the title table, every menu PGC of each language unit (English, else the first)
   in VIDEO_TS.IFO and each VTS IFO, the title PGCs and chapter tables, the menu video attributes.
3. **Pages.** A page is a cell of a menu PGC whose NAV packs carry buttons (PCI highlight information,
   `src/menus/nav.rs`); the cell is searched VOBU by VOBU (by the DSI's end address) for the first NAV pack with
   buttons, up to 120 VOBUs (a minute).
4. **Following** (`src/menus/vm.rs` and `Nav::follow`). Every DVD VM command type is decoded (bit layouts as in
   mpucoder's tables and libdvdnav's decoder) and run on GPRM/SPRM registers. Pages are found the way a player
   meets them: from the first-play PGC and from each menu key (the title menu, each title set's root, chapter,
   audio, subpicture and angle menus), then by pressing every button of every page in the register state the page
   was reached with. A button is followed through pre/post/cell commands, dispatcher PGCs, JumpSS/CallSS to other
   domains, title-set changes and titles shorter than 3 s, until it reaches a page, a title, menu video longer than
   10 s, or a dead end. `rnd` returns 1, 2, 3, … in turn, so a disc that picks a random transition until it finds
   one not yet played (Die Another Day disc 2) gets through. Menu PGC cells with buttons that no path reaches are
   listed afterwards ("not reached …": the parental-lock screens on The Hurricane).
5. **Galleries.** In a PGC with three or more pages, a page after the first with at most five buttons that offer
   no title or menu video an earlier page did not is a gallery page (stills, bios): it is listed only by number
   under `galleries` and not drawn unless `pages` names it. Die Another Day disc 2 has 270 pages, 243 of them
   gallery stills.
6. **Drawing.** The VOBU in which the buttons become active (the highlight's start time) is handed to ffmpeg for
   the frame; the subpicture units of the menu's stream in the cell are reassembled and run-length decoded; the
   subpicture is laid over the frame in its own colours, and inside each button in the button's "selected"
   colours, so every highlight shows; each button is outlined and numbered. The picture is scaled to the display
   aspect (4:3 or 16:9) at 640 px.
7. **Text.** OCR (the existing PaddleOCR pipeline, now also returning each line's box) reads the picture without
   outlines and selection colours at 1.5x; each line goes to the button whose rectangle holds its centre, else
   to a button on its row within 80 px.
8. Pages drawn per call: 30 at most unless `pages` names them.

## The test discs (2026-12-21, on the development container)

| Disc | Time | Pages (full + gallery) | Buttons → title / page / menu video / unresolved | Buttons with text | Titles reached |
|---|---|---|---|---|---|
| Die Another Day disc 2 (`DIE_ANOTHER_DAY_DISC2-20261221-2148`) | 29.1 s | 27 + 243 | 57 / 81 / 0 / 0 | 129 of 138 | 14 of 24 |
| Clone Wars S2 D4 (`STARWARS_CLONE_WARS_S2_DISC_4-20261218-0215`) | 4.3 s | 4 + 0 | 9 / 13 / 0 / 0 | 21 of 22 | 9 of 12 |
| Blade Runner DC, 4:3 side (`nolabel-20261221-1805`) | 4.1 s | 5 + 17 | 11 / 19 / 0 / 0 | 27 of 30 | 2 of 2 |
| Gattaca, DVD-R copy (`DVD_VIDEO-20261221-0532`) | 10.1 s | 12 + 23 | 40 / 38 / 7 / 0 | 85 of 85 | 1 of 1 |
| `CLEARPD-20261221-2239` | 8.1 s | 8 + 0 | 25 / 75 / 0 / 0 | 57 of 100 | 2 of 3 |
| The Hurricane (`HURRICANE-20261221-2239`) | 34.4 s | 29 + 29 | 23 / 127 / 1 / 2 | 130 of 153 | 4 of 9 |

"Titles reached" counts titles some button plays; the others are half-second dispatchers, logos and warnings.
The pictures are 45-79 KB JPEGs (640x480 or 640x360); the JSON is 7-55 KB.

**Clone Wars S2 D4.** As expected: episodes page buttons 1-6 → titles 3-8 (Bounty Hunters … Lethal Trackdown),
special features → title 9 (Attack of the Zillo Beast, 932 s) and title 10 (104 s, the hidden button). Play All
→ title 1, then a 131 s menu video (VMGM PGC 2) after it.

**Die Another Day disc 2.** The special-features disc's menus map completely: Inside Die Another Day (title 2,
its seven segments PGCs 1-7 at 690/547/529/390/482/800/1468 s and Play All PGC 8 at 4906 s, matching MakeMKV's
688/545/527/389/481/798/1465/4893 s entries), Mission Deconstruction (Title Design title 9, Digital Grading
title 10, storyboard and multi-angle pages: titles 3-8 and 12, one button per angle), Equipment Briefing (title
11's five PGCs), Ministry of Propaganda (trailers and TV spots titles 13-15, the Madonna video and making-of in
titles 14 and 9), the image database galleries (VTSM 12, 243 stills) and the "More great MGM releases" pages.

**Blade Runner.** Root, scene index (12 buttons: "start movie" → title 2, a 17 s title before the film; chapters
3-34 and "end credits" → title 1 chapter 36), audio and subtitle pages; the cast page and its bios are a gallery.

**Gattaca DVD-R.** The issue expected the "home video DVD-R" to have no menus; this image is a copy of the
commercial Gattaca disc, menus and all. Its six lost scenes (and the trailer/documentary) are VMGM menu PGCs of
31-562 s: `menu_video` targets, which MakeMKV does not list (disc_titles has title 1 only).

![Gattaca lost scenes page](dvd-menus/gattaca-lost-scenes.jpg)

**The Hurricane.** Root, chapter pages (5 cells), bonus pages (making-of title 6, deleted scenes title 7,
trailer title 2), cast bios, and the two parental-lock pages (English, French). Their "stop" buttons loop on a
1 s VMGM PGC forever, which is what a player does: reported `unresolved: loops back to VMGM PGC 4`. Play → a
47 s VMGM menu video (studio logo) then title 1.

**No menus.** No disc without menus was among the images restored; the unit test `a_disc_without_menus` clears
Clone Wars' menu tables and checks the clean `{"menus": false, …, "note": …}` answer.

## The identifier reads the menus (dr-kpn.2, 2026-12-21)

The identifier and the reviewer have the `menus` tool. The identifier's prompt (`prompts/identifier.md`) has it call
`menus` right after `disc_titles` on every DVD and use it three ways:

- **Extras names.** `extras` are named from the menu's buttons first (then TheDiscDB, then title cards). An extras
  entry can carry `makemkv_index`: MakeMKV lists a multi-PGC title once per PGC and a multi-angle title once per
  angle (Die Another Day disc 2: 47 entries for 15 titles), and a name per title gave all eight parts of title 2 one
  name. `disc_titles` now gives each entry of a multi-angle title its `angle` (MakeMKV's TINFO 15), so the menu's
  `angle` targets match entries without assuming an order. Filing (`name_extras`) looks a name up by title and
  entry, then by title.
- **Episodes.** An episode-selection button whose text is the episode's TMDb title and whose target is the title
  confirms that episode (quoted in `how`); the reviewer accepts the same evidence.
- **Bonus discs.** `identify` takes `extras_only: true` for a disc whose main menu offers only special features;
  filing then files every title as an extra of the film. Independently of the agent, filing no longer takes a
  play-all of one title's own parts as the film (`play_all_of_parts`: at least two shorter entries of the same DVD
  title adding up to its length within 1%, 5 s at least).

**Why production held Die Another Day disc 2.** TMDb's runtime for the film is 133 min; bonus-disc detection
(dr-27l) files a disc as extras only when no title reaches 0.6 of it (79.8 min). Title 2's eighth entry, the
"Inside Die Another Day" play-all, is 4893 s (81.6 min): the sum of its seven parts (688+545+527+389+481+798+1465 s).
It was taken as the film, and since the film was in the library the disc was held `already_exists`.

### Regression (Claude through claude-agent-acp, sonnet, one run each)

Before: the binary from main before this change (f50023c, no `menus`); after: this change. Agent on a workstation, tool
server in disc-ripper-dev. Scripts: `research/raw/dr-kpn.2/run.py` (runs) and `plans.py` (filing plans, no
`--apply`, from a rip.json listing every MakeMKV entry). Raw runs are kept outside the repo. The
regression discs used before (dr-ece's five, exp-acp's list) are archived except Clone Wars S2 D4, so the set is
the four DVDs restored for the menu work with a known answer.

| Disc | Identity before / after | Episodes before / after | Extras named before / after | Filing plan before / after | Time, cost before / after |
|---|---|---|---|---|---|
| Die Another Day disc 2 | Die Another Day (2002, 36669), 0.9 / same, `extras_only` | – | 2 names for 46 entries (title 2's eight parts one name; title 13's three trailers one name) / **47 of 47**, each the menu's | title 2's play-all as the film (production: held `already_exists`) / **all 47 to the film's extras, no hold** | 157 s, $0.16 / 77 s, $0.31 |
| Clone Wars S2 D4 | The Clone Wars (2008) S2, 0.9 / same, 0.95 | titles 3-8 = E17-22, **none confirmed**, 0.70-0.75 / E17-22, **all six confirmed** by the episode menu, 0.93 | title 9 / title 9 (title 10, the hidden button, has no text: left out) | held `low_confidence` x6 (+ `already_exists`: the dev library has them) / `already_exists` only | 148 s, $0.17 / 117 s, $0.14 |
| Blade Runner DC (`nolabel-20261221-1805`) | Blade Runner (1982, 78), 0.9 / same, 0.95 | – | – (title 2 is a 17 s intro) | title 1 the film / same | 24 s, $0.04 / 28 s, $0.06 |
| Gattaca (`DVD_VIDEO-20261221-0532`) | Gattaca (1997, 782), 0.9 / same, 0.97 | – | – (its extras are menu video, not ripped: dr-kpn.5) | title 1 the film / same | 28 s, $0.04 / 34 s, $0.10 |

No regressions: identities, TMDb ids and the episode map are the same; confidence rose on every disc. Die Another
Day disc 2's 47 names were checked against the menu map (PGC lengths for title 2, 9, 13 and 14, `angle` for titles
3-8 and 12): all 47 right. The old identify answer with the new filing (play-all guard alone) also files no main
feature. A haiku protocol check (two runs, $0.02 each) answered the same on Die Another Day disc 2, 47 of 47
entries named, two of them with the OCR's "O Camera" for "D Camera" uncorrected (sonnet corrected it).

## Not decoded, or approximated

- Registers start as a region 1 player with English preferred and a 16:9 screen, GPRMs at 0; a disc whose menus
  depend on state set elsewhere (a title played earlier, a navigation timer, a counter-mode GPRM) is followed in
  that one state. Counter-mode GPRMs are plain registers.
- Menus authored inside titles (a title whose cells carry buttons) are not looked at, only menu domains.
- Only the first subpicture display sequence of a unit is drawn, at the highlight's start; button "action"
  colours and auto-action timing are not drawn. With several button groups, the 4:3/wide group is used.
- One menu language unit (English, else the first); others are listed in `menu_languages`.
- OCR reads stylised menu fonts imperfectly ("Stunts6 Special Effects", "Backk") and decorative text appears in
  `text`; labels beside thumbnails are found by row and may take a neighbour's line (Hurricane's chapter pages
  give "17 18 The Last Stand"). The picture is the check.
- Blu-ray menus are dr-kpn.3 (HDMV) and dr-kpn.4 (BD-J); on a Blu-ray capture the op only says which kind (below).

## Tests

`cargo test menus`: IFO tables, a NAV pack's buttons, the command decoder and VM, subpicture run-length decoding,
and the page maps of the four test discs from fixtures in `tests/fixtures/menus/` (their IFOs and the NAV packs
the map reads, cut to the PCI and DSI start: 0.2-1.4 MB each).

## Blu-ray: which kind of menu (dr-kpn.3, 2026-12-22)

A Blu-ray's menus are run either by HDMV movie objects (navigation commands in MovieObject.bdmv, the menu pages an
Interactive Graphics stream in a menu clip) or by a BD-J (Java) program. `BDMV/index.bdmv` says which: its
first-playback and top-menu entries each name an HDMV movie object or a BDJO file (`src/menus/bdindex.rs`, layout
as libbluray's `index_parse.c`). On a Blu-ray capture the `menus` op now reads it from `disc.iso` and answers
instead of refusing:

```json
{"menus": false, "kind": "bluray", "menu_kind": "bd-j", "first_play": {"type": "bdj", "bdjo": "00000"},
 "top_menu": {"type": "bdj", "bdjo": "00000"}, "titles": {"hdmv": 8, "bd-j": 3}, "note": "Blu-ray menus not read: ..."}
```

| Disc | First play | Top menu | Titles HDMV / BD-J | Menus |
|---|---|---|---|---|
| E.T. (`ET_DOM-20261221-0459`) | BD-J 00002 | BD-J 00000 | 2 / 79 | BD-J (JAR/ holds the menu art, e.g. `ETNAComposite*.png`) |
| Dune: Part Two (`DUNE_PART_TWO-20261221-0246`) | BD-J 00000 | BD-J 00000 | 8 / 3 | BD-J (titles 4-11 name HDMV movie objects 0, 3 and 4; the menus are the BD-J top menu) |

Both test discs are BD-J, so the HDMV decoder (IG stream, pages, buttons, commands to playlists) has no disc to be
built and checked against; dr-kpn.3 waits for an HDMV disc to be restored from the archive (older Blu-rays, e.g.
the Mad Men S2 Blu-ray backups). BD-J is dr-kpn.4.

### An HDMV index entry is not an HDMV menu (2026-12-22)

The archive's Mad Men season 2 disc 2 (`MAD_MEN_SEASON2_DISC2-20261217-2241`, a MakeMKV backup folder, so its
clips are decrypted) has HDMV entries for first playback and top menu, but they are stubs. MovieObject.bdmv holds
three movie objects of 2117, 132 and 824 commands (compiled code: thousands of register moves and bit tests on
GPR 2552-2601 and GPR 4075/4076), and object 0 (first playback) ends in `JumpTitle 5`, BD-J object 00005, object 1
(top menu) ends in `JumpTitle 1`, BD-J 00000. Of its 500 titles, 8 are BD-J and 492 name movie object 0. No clip
carries an IG stream: the 18 clips under 200 MB were scanned whole and the five episode and extra clips
(00290 and 00292-00295) for their first 20 MB, and no PID in 0x1400-0x141F was found. All 22 playlists' STN tables
list 0 IG streams (00686: 1 video, 3 audio and 3 PG streams). The menus are BD-J.

So the `menus` op now runs the first-playback and top-menu movie objects (`src/menus/mobj.rs`: every HDMV
command decoded and run on 4096 GPRs and 128 PSRs as in libbluray's hdmv_vm.c) and reports where they lead.
`menu_kind` is `bd-j` when either leads to a BD-J title:

```json
{"menus": false, "kind": "bluray", "menu_kind": "bd-j", "first_play": {"type": "hdmv", "movie_object": 0},
 "top_menu": {"type": "hdmv", "movie_object": 1}, "titles": {"hdmv": 492, "bd-j": 8},
 "first_play_leads_to": {"bd_j_title": 5, "bdjo": "00005", "via": ["title 5"]},
 "top_menu_leads_to": {"bd_j_title": 1, "bdjo": "00000", "via": ["title 1"]}, "note": "..."}
```

| Disc | index.bdmv first play / top menu | Leads to | Menus |
|---|---|---|---|
| E.T. | BD-J 00002 / BD-J 00000 | (BD-J itself) | BD-J |
| Dune: Part Two | BD-J 00000 / BD-J 00000 | (BD-J itself) | BD-J |
| Mad Men S2 D2 | HDMV object 0 / HDMV object 1 | BD-J title 5 (00005) / BD-J title 1 (00000) | BD-J |

The op reads a backup folder (`backup/BDMV`) when the capture has one, else disc.iso (navigation files only).

**The HDMV reader, built but not yet checked against a disc.** For an HDMV disc whose top menu reaches a
playlist with an IG stream, the op lists the menu's pages and where each button goes, without pictures:

- `src/menus/mpls.rs`: playlists (play items, clips, in/out times, stills, angles, chapter marks, the STN table's
  IG streams and sub-paths), layout as libbluray's mpls_parse.c.
- `src/menus/ig.rs`: the IG stream of a clip (its first 48 MB): PES on PID 0x1400-0x141F, segments (ICS, PDS, ODS,
  END) assembled across fragments, the interactive composition (pages, in/out effects, BOGs, buttons with their
  normal/selected/activated objects and commands), palettes, run-length decoded objects; layout as libbluray's
  ig_decode.c.
- `src/menus/bluray.rs`: from first playback and top menu, each page, each button pressed in the register state
  the page was reached with; a button's commands and the movie objects it jumps to or calls run until
  `SetButtonPage` (another page), a playlist with an IG menu (another menu), a playlist of 3 s or more (the
  target: `dvd_title` = playlist number, `chapter` for PlayPLatMK, `length_s`, `clips`), a BD-J title, or
  something unresolved. Shorter playlists are played through. `menus bluray-dump DIR` prints a backup folder's
  titles, movie objects, playlists and IG pages; `menus bluray-trace DIR` where first play and top menu lead.

Tests: Mad Men's index.bdmv, MovieObject.bdmv and two playlists (`tests/fixtures/menus/mad_men_s2d2.*`), and a
made-up IG stream (two pages, buttons with SetButtonPage, PlayPL, a GPR set and JumpObject to a PlayPLatMK
dispatcher, JumpTitle to BD-J) that checks the decoder and the button map. Still to do on a real HDMV disc: draw
the pages (the button objects with their palette over the clip's frame), read them by OCR, and check the map.

**For the HDMV reader: the menu clips are encrypted in disc.iso.** A capture's `disc.iso` is the raw AACS-encrypted
image; only titles of 60 s or more (`BD_MIN_TITLE_S`) are decrypted, into `titles/` as MKV. On Dune's
`STREAM/00012.m2ts` every 6144-byte aligned unit has its copy-permission bits set and no TS sync byte after its
first 16 bytes. An IG menu clip is usually a short m2ts (often under 60 s, and often not in any playlist MakeMKV
lists), so the reader needs it decrypted first: `capture::decrypt_offline` with the capture's `discatt.dat` can
decrypt a bare stream file (index.json key 100000 + stream number), with the minimum length lowered for menu clips.
index.bdmv, MovieObject.bdmv, the MPLS and CLPI files are not encrypted.
