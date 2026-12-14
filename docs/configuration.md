# Configuration reference

One JSON file per machine. A `server` section makes the process a server, a `worker` section makes it a worker, both make it both. Every field below is optional unless marked required; omitted fields use the default shown.

Validate with `aurarr check -c config.json`. Add `"$schema": "./config.schema.json"` (path relative to the config file) for completion in VS Code. `aurarr schema` prints the schema.

Top level: `log_level` (default `info`; `debug` shows ffmpeg command lines).

The environment variable `AURARR_TOKEN`, when set and not blank, replaces `token` in both `server` and `worker`, so the secret can stay out of the file (Compose `.env`, launchd `EnvironmentVariables`, or a machine-level variable for the Windows SYSTEM task: `setx /M AURARR_TOKEN ...`). The token travels over plain HTTP; put a TLS reverse proxy in front if workers connect over the internet.

## Server

| Field | Default | Meaning |
|---|---|---|
| `listen` | `0.0.0.0:8790` | HTTP listen address. The Docker healthcheck expects port 8790 |
| `token` | required | Shared secret. Workers and the CLI send it as a bearer token. Generate one with `openssl rand -hex 32`. Can be omitted when `AURARR_TOKEN` is set |
| `data_dir` | `./data` | SQLite database, plus default `staging/` and `trash/` |
| `staging_dir`, `trash_dir` | under `data_dir` | Put both under the same mount as the media (see [Storage layout](#storage-layout)). Also settable per library |
| `retention_days` | 7 | Days to keep originals in trash. 0 deletes immediately after a successful replace. Per library override |
| `scan.interval_minutes` | 360 | Scheduled full scan. 0 disables |
| `scan.on_start` | `first_run` | `never`, `first_run` (scan at startup until one full scan of every library has finished), `always` |
| `scan.min_file_age_secs` | 600 | Ignore files modified more recently (still being written) |
| `scan.extensions` | mkv mp4 m4v mov avi ts m2ts webm | Files to consider |
| `scan.exclude` | `["@eaDir", "#recycle"]` | Skip paths containing any of these substrings, case-insensitive. Setting it replaces the default list |
| `scan.skip_hidden` | true | Skip files and folders whose name starts with `.` (macOS `._*` files, `.Trash-*`, `.recycle`) |
| `scan.probe_concurrency` | 4 | Files probed with ffprobe in parallel. Mostly affects the first scan |
| `webhooks_enabled` | true | Accept arr webhooks |
| `lease_secs` | 120 | A worker that stops heartbeating for this long loses its job |
| `max_attempts` | 3 | Failures before a job is marked failed |
| `processed_tag` | `AURARR` | Metadata key written into outputs; prevents re-processing loops |
| `verify` | 1s / 0.5% | Allowed duration difference between source and output |
| `languages` | `{}` | Extra language aliases, e.g. `{ "Cantonese": ["yue", "chi", "zho"] }` |
| `encoders` | `{}` | Override built-in encoder args or add encoders |
| `arrs` | `{}` | Named Radarr/Sonarr instances: `kind`, `url`, `api_key`, `api_base` (`/api/v3`), `path_map`, `rescan` (true), `rename` (false) |
| `jellyfin` | none | `url`, `api_key`, `path_map`. Told about replaced files |
| `profiles` | `{}` | Named profiles, see below |
| `libraries` | `[]` | `name`, `path`, `profile` (`default`), `arr`, optional `staging_dir`, `trash_dir`, `retention_days` |

### Storage layout

A replacement renames the new file into place and hard-links the original into trash. Both only work when the staging/trash folder and the library are on the same filesystem **and the same mount point**. In Docker, two bind mounts of the same disk (`/srv/data/media:/media` and `/srv/data/trash:/trash`) count as different mount points. Otherwise every output and every original is copied in full, and the trash needs room for `retention_days` worth of originals. The server logs a warning at startup when this happens.

A job is not started while the library's staging folder has less free space than the source plus 1 GiB, or the worker's `scratch_dir` less than twice the source plus 1 GiB. The server logs this at most every ten minutes.

Mount one parent folder and keep staging and trash inside it, outside the library folders:

```
/data/media/movies               library
/data/media/tv                   library
/data/media/.aurarr/staging  staging_dir
/data/media/.aurarr/trash    trash_dir
```

### Path maps

`path_map` entries are `{ "from": "...", "to": "..." }` prefix rewrites, longest match first.

- For an arr, they turn the arr's paths into the server's. Radarr sees `/movies`, the server sees `/data/media/movies`: `[{ "from": "/movies", "to": "/data/media/movies" }]`.
- For Jellyfin, they turn the server's paths into Jellyfin's. The server sees `/data/media`, Jellyfin sees `/media`: `[{ "from": "/data/media", "to": "/media" }]`.

When every container mounts the same host folder at the same path, no maps are needed.

### Arrs

After a replace the server asks the arr to rescan the movie or series. The arr folds a rescan into an identical one already running, which may have read the old file, so the server waits for that one to finish and asks again. With `rename`, the server waits for the rescan and then asks the arr to rename the item's files to its naming format, so names that mention the codec or audio match the new file. The arr renames every file of the item that does not match its format, not only the replaced one.

If a profile sets `output_extension`, the arr sees the old file disappear on rescan. With "Unmonitor Deleted Movies" (Radarr) or "Unmonitor Deleted Episodes" (Sonarr) turned on under Media Management, the item is unmonitored. The server checks this setting at startup and logs a warning when it is on.

Both arrs report English when TMDB's original language is not in their language table. When Radarr reports English but the original title is in a non-Latin script (e.g. `女兵外传`), the language is treated as unknown and audio is left alone. Sonarr sends no original title, so this check does not apply to series.

## Profiles

A profile with no fields changes nothing. Set only what you need. `inherits` names a parent profile; fields you set override the parent's. Libraries without `profile` use `default`, which is a no-op unless you define it.

```json
"default": {
  "audio":     { "keep": ["original"], "drop": [], "keep_untagged": true, "require_original": true },
  "subtitles": { "keep": ["original", "English"], "drop": [], "keep_untagged": true, "keep_forced": true },
  "video": {
    "enabled": true,
    "targets": ["hevc"],
    "skip_codecs": ["hevc", "av1"],
    "min_gb_per_hour": 4.0,
    "min_savings_percent": 15,
    "allow_software": false,
    "hdr": "skip"
  },
  "dolby_vision": "skip",
  "keep_attachments": true,
  "keep_data_streams": true,
  "output_extension": null,
  "skip_when_only": [],
  "hardlinked": "skip"
}
```

Language tokens: `"*"` (everything), `"original"`, a language name (`"Japanese"`), or a code (`"ja"`, `"jpn"`). `drop` is applied after `keep`.

**Audio and the original language.** Audio is changed only if the arr returns an original language **and** at least one audio track is tagged with it. This applies to every audio rule that could remove a track, including lists without `"original"` such as `["eng"]`. If the arr says "Unknown", the library has no arr, the file is not in the arr, or no track matches, audio is left exactly as it is. If the arr is unreachable, the file is retried on a later scan. Audio is also left alone if the rules would remove every track. To apply a list like `["eng"]` without asking the arr, set `"require_original": false`; it has no effect when `keep` contains `"original"`.

**Subtitles and `"original"`.** If `"original"` is listed and the arr does not know the original language, subtitles are left untouched. When it is known, subtitles do not need to contain it.

In both lists, a track in the original language is never dropped while `"original"` is in `keep`, even if `drop` names that language.

**Video.** Encoding happens only if `enabled`, the codec is not in `skip_codecs` or already a target, and at least one of `min_bitrate_kbps`, `min_size_mb`, `min_gb_per_hour` is exceeded (if none are set, every file qualifies). A worker uses the first target it has an encoder for. Hardware encoders are preferred; software encoders (`libx265`, `libsvtav1`, `libx264`) are used only with `allow_software`. If the result is not at least `min_savings_percent` smaller, it is discarded; if tracks were to be dropped, a stream-copy job is queued instead. HDR is skipped by default (`"hdr": "encode"` re-encodes as 10-bit). Dolby Vision files are skipped by default (`"remux_only"` allows track cleanup without re-encoding).

**Skipping minor changes.** Every job copies the whole file to a worker and back, even when it only drops a few small tracks. `skip_when_only` lists track changes that are not worth that on their own: `"subtitles"`, `"audio"`, `"attachments"`, `"data"`. When every stream a plan would drop is of a listed kind and the video is not re-encoded, the file is skipped and the reason is saved, e.g. `only subtitles would change (skip_when_only); drop subtitle #2 (bul, subrip); ...`. If anything else changes, the job runs and drops the listed tracks too. With `["subtitles", "audio"]` only re-encodes run. The same check decides whether a stream-copy job is queued after an encode that saved too little. Already-queued jobs keep their plan; files evaluated before the change are re-evaluated by `aurarr scan --force`.

**Hard links.** A file with other hard links (a torrent client still seeding the download, for example) is skipped by default (`"hardlinked": "skip"`): replacing it frees no space while the other copy exists, and the copy is no longer the same file. The file is listed as `hardlinked` and is picked up by a later scan once the other links are gone. `"replace"` processes such files anyway; the other links keep the original.

### Profile recipes

```json
"cleanup-only": { "inherits": "default", "video": { "enabled": false } }
"anime":        { "inherits": "default", "audio": { "keep": ["original", "English"] } }
"english-only": { "audio": { "keep": ["English"], "require_original": false }, "subtitles": { "keep": ["English"] } }
"shrink-only":  { "video": { "enabled": true, "targets": ["hevc"], "min_gb_per_hour": 3.0 } }
"4k":           { "inherits": "default", "video": { "enabled": false }, "dolby_vision": "remux_only" }
"no-sub-only":  { "inherits": "default", "skip_when_only": ["subtitles"] }
```

## Worker

| Field | Default | Meaning |
|---|---|---|
| `name` | hostname | Shown in `jobs` |
| `server_url` | required | e.g. `http://192.168.1.10:8790` |
| `token` | required | Same as the server's. Can be omitted when `AURARR_TOKEN` is set |
| `accepts` | `["remux", "encode"]` | Job kinds this worker takes |
| `max_jobs` | 1 | Concurrent jobs |
| `encoders` | auto-detect | Encoder names in preference order. `null` test-encodes every known encoder at startup and keeps those that work |
| `transport` | `http` | `http` (download/upload) or `direct` (shared mount) |
| `path_map` | `[]` | Server path to local path, for `direct` |
| `scratch_dir` | OS temp | Downloads and outputs while working (`http` only). Needs room for two copies of the largest file; jobs that do not fit are left for another worker |
| `ffmpeg_path` | `ffmpeg` | Set it explicitly for services: launchd and Task Scheduler do not use your shell's PATH |
| `poll_secs` | 15 | Idle poll interval |
| `transfer_idle_secs` | 300 | A download or upload that moves no data for this long is interrupted. Downloads resume where they stopped (up to 5 tries); uploads restart once |
| `ffmpeg_stall_secs` | 1800 | ffmpeg is killed and the job fails when its output position does not advance for this long. 0 disables |

Built-in encoders: `hevc_nvenc`, `hevc_videotoolbox`, `hevc_qsv`, `hevc_amf`, `hevc_vaapi`, `libx265`, `av1_nvenc`, `av1_qsv`, `av1_amf`, `av1_vaapi`, `libsvtav1`, `h264_nvenc`, `h264_videotoolbox`, `h264_qsv`, `h264_amf`, `libx264`. Override quality or add one under the server's `encoders`:

```json
"encoders": { "hevc_nvenc": { "args": ["-preset", "p6", "-rc", "vbr", "-cq", "26", "-b:v", "0"] } }
```

`args` hold encoder options only. Do not put `-c`, `-c:v`, `-map` or an output path in them: the encoder is selected per stream by name, and a bare `-c:v` would also re-encode cover art.
