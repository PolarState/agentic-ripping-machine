# Library layout: sections, naming patterns, and `library setup`

dr-pt0, 2026-12-18. disc-ripper files into the library the way the library is already laid out, rather than into
four fixed folders with one naming scheme.

## The whole thing in one example

A Plex library keeps kids' titles in their own library roots and tags folders with TMDb and TVDB ids:

```
/mnt/media/Movies/Regular/Blade Runner (1982) {tmdb-78}/Blade Runner (1982) {tmdb-78}.mkv
/mnt/media/Movies/Kids/Paddington (2014) {tmdb-116149}/Paddington (2014) {tmdb-116149}.mkv
/mnt/media/TV Shows/Regular/Mad Men (2007) {tvdb-80337}/Season 01/Mad Men (2007) - s01e01 - Smoke Gets in Your Eyes.mkv
```

With `paths.library = "/mnt/media"`, `disc-ripper library setup` runs the librarian agent (prompts/librarian.md).
It explores the folder with the read-only `library_tree` tool and proposes:

```toml
[library]
sections = [
    { path = "Movies/Regular", role = "movies" },
    { path = "Movies/Kids", role = "kids_movies" },
    { path = "TV Shows/Regular", role = "tv" },
    { path = "TV Shows/Kids", role = "kids_tv" },
]
movie_pattern = "{title} ({year})< {{tmdb-{tmdb}}}>/{title} ({year})< {{tmdb-{tmdb}}}>"
episode_pattern = "{show} ({show_year})< {{tvdb-{tvdb}}}>/Season {season:02}/{show} ({show_year}) - s{season:02}e{episode:02}< - {episode_title}>"
extras_folder = "Other"
```

disc-ripper checks the proposal against the real files and prints it with the check (for each section, how
many of its files the pattern names, with examples of files that match and files that don't) and with where two
sample discs would go:

```
a film:     Movies/Regular/The Princess Bride (1987) {tmdb-2493}/The Princess Bride (1987) {tmdb-2493}.mkv
an episode: TV Shows/Regular/Mad Men (2007) {tvdb-80337}/Season 02/Mad Men (2007) - s02e01 - For Those Who Think Young.mkv
```

On a terminal it asks `Write this layout to /config/disc-ripper.toml? [y/N]`. Otherwise it leaves
`proposal.toml` in the run folder, which you can edit and then accept with
`disc-ripper library setup --accept <file>`. Nothing is written without that confirmation. From then on,
filing, `library_list`, `library_order` and the path checks all follow the layout.

## Commands

| command | what it does |
|---|---|
| `disc-ripper library setup` | the librarian explores `paths.library` and proposes a layout; you confirm (y/N on a terminal) or accept the file later |
| `disc-ripper library setup --describe "TEXT"` | you describe the layout in your own words; the same agent turns it into a layout, checks it against the folder, and says where the folder disagrees |
| `disc-ripper library setup --accept FILE` | writes a proposal into the settings file: `[library]` sections, patterns, `extras_folder`, `layout_confirmed`. The old file is kept as `<file>.toml.bak`, and every other setting and comment stays as it was |
| `disc-ripper library show` | the layout in use, checked against the library (no agent) |

The run folder is `<runs>/library-setup-<time>/`. It holds the prompt, the ACP log, `tool_calls.librarian.jsonl`,
`layout.librarian.json` (the answer and its check), `layout.refused.json` if the first answer was sent back, and
`proposal.toml`.

## Sections and roles

`[library] sections` lists folders under `paths.library` (relative paths, which may be nested, such as `Movies/Kids`).
Each one has a role:

| role | meaning |
|---|---|
| `movies`, `tv` | where films and series are filed: the first section with each role. Both are required |
| `kids_movies`, `kids_tv` | where children's films and shows go (by `kids_split` and the rating lists), if present; otherwise `movies` / `tv` |
| `other` | a library folder that is never filed into (4K, anime, documentaries, DVR, home videos). `library_list` can still read it |

When a section of the same kind is not the first, it is still searched: a show's existing folder is found in any
`tv` or `kids_tv` section. Only the target section counts for `already_exists` (the same film in movies and
movies-4k is normal).

Older settings keep working. Plain names (`sections = ["movies", "kids_movies", "tv", "kids_tv"]`) take their
role from the name, and a name in `tv_sections` is `tv` (`kids_tv` for "kids_tv"). Any other name is `other`.
Until a layout is confirmed, the defaults file exactly as before.

## Naming patterns

A pattern names the folders and the file, without the extension. Parts are separated by `/`.

- `{name}` is a value, and `{name:02}` is a number padded to 2 digits (`{absolute:000}` would pad to 3).
- `<...>` is left out when a value inside it is unknown. For example, `< - {episode_title}>` drops the separator
  together with an unknown title.
- `{{` and `}}` are literal braces (Plex tags: `{{tmdb-{tmdb}}}`).
- Values are cleaned for file names: a colon becomes " - ", and `\ / * ? " < > |` are dropped.
- If a value outside `<...>` is empty, its leftovers are removed: empty brackets, an ID tag without its id
  (`{tmdb-}`, `[tvdbid-]`), a separator at either end, and doubled spaces. A pattern written without `<...>`
  (the live librarian wrote one) still gives `Mad Men - s02e01` and never `Mad Men () - s02e01 - `.

| values | |
|---|---|
| films | `title`, `year`, `tmdb`, `imdb`, `genre` |
| episodes | `show`, `show_year`, `tmdb`, `tvdb`, `imdb`, `genre`, `season`, `episode`, `episode_title`, `show_folder` |

- **Films.** The last part is the file, and the part before it is the film's folder (extras go in
  `<folder>/<extras_folder>/`). A one-part pattern is a flat section (Kodi): the file sits among the others, and a
  folder of its name is made only for extras. The film is looked for (`already_exists`) among the entries of the
  folder that holds the film's folder.
- **Episodes.** The first part that names the show (`{show}` or `{show_folder}`) is the show folder. Parts
  before it are grouping folders (a genre), and parts after it are the season folder and the file. If the
  show's folder already exists in any TV section (matched on the name without its year and tags), it is reused.
  `{show_folder}` is that folder's own name, which is how the default pattern keeps today's rule that files are
  named after the existing folder.
- **`{genre}`** is the first of the title's TMDb genres that already has a folder in the section, and otherwise
  the first genre.
- **`{tvdb}` and the show's `{imdb}`** come from TMDb's external ids. They are fetched only when the episode
  pattern uses them.

The defaults reproduce the earlier behaviour:
`{title}< ({year})>/{title}< ({year})>` and
`{show}< ({show_year})>/Season {season:02}/{show_folder} - s{season:02}e{episode:02}< - {episode_title}>`.

## How a proposal is checked

`layout::check` walks each section, at most 20,000 video files and a few levels deeper than the pattern. It leaves
out extras: files in Plex, Jellyfin or Kodi extras folders, in `extras_folder`, in disc structures, and files with
`-trailer`-style suffixes. In TV sections it keeps only files whose names carry an episode number. It then counts
how many of the remaining files the pattern names. A name followed by a version, part or quality suffix
(` - Final Cut`, `-cd1`, `-E02`, ` [Bluray-1080p]…-GRP`) counts as named and is reported separately.

**Problems** block a layout, which is then neither written nor used: an unknown role, a path outside the library
or listed twice, no `movies` or `tv` section, an unparsable pattern, an unknown value, a missing `{title}` or
`{season}`/`{episode}`, or an episode pattern without a show folder.

**Warnings** are for a person to read: a section that does not exist yet, or a section with at least 4 files of
which the pattern names fewer than half.

The librarian's `propose_layout` call is checked the same way, and so are its `examples`: each must be a real file
in a section that its pattern names. The first call with any problem or warning is sent back with the list. A
second call is recorded as it is, like the identifier's `episodes` call.

## Results

### The 11 library fixtures (tests/fixtures/libraries)

`layout::tests::fixture_layouts_file_where_expected` does the following for each fixture:

1. builds the fixture's tree;
2. writes the fixture's known answer (sections with kind and audience, and the naming templates) as our sections
   and patterns;
3. files the two test discs (The Princess Bride, Mad Men S02E01) through `movie_dest` / `show_folder` /
   `episode_dst`;
4. compares the result with the fixture's `[[expect]] main` (exact, or a prefix where the fixture leaves a
   quality suffix open), and checks that `film_in_section` at the computed lookup folder finds the film exactly
   where the fixture expects `already_exists`.

**21 of 22 expectations pass. The 22nd, ARM's TV, is skipped: ARM has no episode naming to express.** That
covers ID tags in Plex, Jellyfin and Kodi syntax, nested kids roots, unpadded `Season 2` with show folders that
have no year, a flat Kodi section, `1x01` names, genre grouping folders (Comedy is picked from Princess Bride's
four genres because only that folder exists), a mergerfs pool, and the two `already_exists` holds
(trash-unraid-plex, mergerfs-multidisk).

`fixture_layouts_match_their_trees` runs each fixture's own layout through `check` against its own tree. The
fixtures are mixed on purpose, so the misses are the untidy entries the research put there:

| fixture | films named | episodes named | what is not named |
|---|---|---|---|
| arm-completed | 3/4 | 0/0 | a film without a year (ARM's fallback) |
| disc-folders-iso | 4/4 | 2/2 | |
| genre-and-disc-volumes | 8/10 | 3/3 | Unsorted raw rips |
| jellyfin-official | 6/8 | 3/6 | an untagged older film (`-cd1` parts); Bluey files without episode titles |
| kodi-flat | 3/9 | 5/5 | films in folders (stacks, extras), scene-style and tagged flat names |
| mergerfs-multidisk | 6/6 | 6/6 | |
| plex-kids-nested | 7/9 | 9/9 | a scene-named file, a flat file beside the folders |
| plex-many-libraries | 10/10 | 7/7 | |
| plex-official | 4/7 | 4/8 | untagged older entries, edition folders, pt1/pt2, date-based Colbert |
| trash-synology-jellyfin | 4/5 | 9/9 | |
| trash-unraid-plex | 5/6 | 4/5 | |

### Filing unchanged under the defaults

`disc-ripper file RUN_DIR` (plan only, never `--apply`) on copies of five real runs (a film, three TV discs and an
anime disc) gave byte-identical filing.json output before and after the layout work (47 destinations, holds
included).

### A librarian run on a real Jellyfin library

`library setup` (Haiku, read-only) took 30 s and cost about $0.02. It found the four film and series sections with
the right roles and a home-videos folder as `other`, left out working folders (staging, transcodes, @eaDir),
recognised Jellyfin from `transcodes/.jellyfin-transcode`, proposed the existing patterns, and asked sensible
questions (a 4K library? ID tags? kids titles to kids sections automatically?). Its one weakness, an episode pattern
written without `< - {episode_title}>`, led to the cleanup rule above.

## Not done here

- Quality, edition and version values (`{quality}`, `{edition}`) for Radarr- or Sonarr-managed trees. The
  fixtures' TRaSH layouts are matched as prefixes for now.
- Following an existing show's own season folder style (`Season 1` beside a `Season {season:02}` pattern).
- The extras folder by extra type (Plex's eight folders) is dr-i91. The web UI's settings page (dr-9lt) can call
  the same `layout::check`, `describe` and `accept`.
