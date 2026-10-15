# aurarr design

## Goal

Clean up and shrink media files on a Linux home server (arr stack + Jellyfin) using
GPUs on other machines (Windows/NVIDIA, macOS/Apple Silicon), without shared-mount
setup pain.

Three operations per file, all driven by config:

1. Drop audio tracks not in the keep list (default intent: original language only).
2. Drop subtitle tracks not in the keep list.
3. Re-encode video when it exceeds configured thresholds.

## Decisions (agreed with user)

| Topic | Decision |
|---|---|
| Config | JSON, with a generated JSON Schema. Nothing hard-coded; built-in values are only defaults. |
| Roles | One binary. Config sections decide roles (rathole style): `server`, `worker`, or both. |
| Rules | Named profiles with `inherits`; each library folder references one profile. |
| Triggers | Arr webhooks, scheduled scan, manual CLI scan. Each toggleable. |
| Originals | Moved to a trash dir, purged after `retention_days` (0 = delete immediately). |
| Transport | Per worker: `http` (download/upload) or `direct` (worker sees library paths, with path map). |
| Server encoding | Server only processes jobs if its config has a `worker` section. |
| UI | CLI only. |

### Audio rule (user-specified)

When the audio keep list contains `original`, audio is only modified when BOTH:
- the arr API returns an original language for the item, and
- at least one audio track in the file matches that language.

Otherwise the audio is left untouched. Additional safety: a plan that would leave zero
audio tracks leaves audio untouched.

## Architecture

```
            webhook / schedule / CLI
                     |
   +-----------------v-----------------+
   | server                            |
   |  scanner -> ffprobe -> planner    |
   |  arr client (original language)   |
   |  SQLite job queue                 |
   |  HTTP API (bearer token)          |
   |  finaliser (verify, trash, swap,  |
   |             rescan arr/jellyfin)  |
   +-----------------^-----------------+
                     | HTTP: claim, heartbeat, source GET, result PUT, complete/fail
        +------------+-------------+
   worker (Win/NVENC)        worker (Mac/VideoToolbox)       [optional worker on server]
```

Invariants:
- The server owns every decision. Workers execute the plan they receive.
- Workers never write into a library. Output goes to staging; only the finaliser swaps files.
- The original is never removed until the output passes verification.

## Components

### Config (`src/config/`)
Top level: `{ "server"?: ServerConfig, "worker"?: WorkerConfig, "log_level"?: string }`.
At least one role is required. `aurarr schema` prints the JSON Schema.

ServerConfig: `listen`, `token`, `data_dir`, `ffprobe_path`, `staging_dir`, `trash_dir`,
`retention_days`, `scan` (`interval_minutes`, `on_start`, `min_file_age_secs`,
`extensions`, `exclude`), `lease_secs`, `max_attempts`, `processed_tag`, `arrs` (map
name -> `{kind: radarr|sonarr, url, api_key, api_base, path_map, rescan}`), `jellyfin`
(`{url, api_key, path_map}`), `languages` (name -> codes overrides), `encoders`
(encoder name -> `{input_args, args, args_10bit, video_filter}` overrides),
`profiles`, `libraries` (`{name, path, profile, arr?, staging_dir?, trash_dir?}`),
`webhooks_enabled`.

Profile (all fields optional, merged over `inherits` chain, then built-in defaults):
- `audio`: `{keep, drop, keep_untagged}`; tokens are `original`, `*`, language codes or names.
- `subtitles`: `{keep, drop, keep_untagged, keep_forced}`.
- `video`: `{enabled, targets: [codec], skip_codecs, min_bitrate_kbps, min_size_mb,
  min_gb_per_hour, min_savings_percent, allow_software, hdr: skip|encode,
  filter}`.
- `dolby_vision`: `skip` (do not touch file) | `remux_only`.
- `keep_attachments`, `keep_data_streams`, `output_extension` (null = same as source).

Built-in profile defaults are no-ops (`keep: ["*"]`, video disabled) so an empty profile
never changes files.

WorkerConfig: `name`, `server_url`, `token`, `accepts` (`remux`, `encode`), `max_jobs`,
`encoders` (`"auto"` or ordered list), `transport` (`http`|`direct`), `path_map`,
`scratch_dir`, `ffmpeg_path`, `ffprobe_path`, `poll_secs`.

### Languages (`src/lang.rs`)
Built-in table: language name -> ISO 639-1, 639-2/B, 639-2/T codes (~60 languages).
Config `languages` extends or overrides. Matching is case-insensitive on any code or the
name. Tracks with no tag or `und` are "untagged".

### Probe (`src/media/probe.rs`)
Runs `ffprobe -print_format json -show_format -show_streams`. Extracts per stream: index,
type, codec, language, forced/default/attached_pic dispositions, pix_fmt, color
primaries/transfer/space, Dolby Vision side data; format duration, size, bitrate, tags.

### Planner (`src/media/plan.rs`)
Pure function: `(MediaInfo, ResolvedProfile, Option<original_language>) -> Decision`.
Decision is `Skip(reason)` or `Job(JobPlan)`. JobPlan lists input stream indexes to keep
(in source order), whether video is encoded, target codec preference, 10-bit flag, color
tags, output extension. If nothing changes, `Skip("no changes")`.

Video encode triggers when enabled, codec not in `skip_codecs`, no processed tag, and
(no threshold set OR any threshold exceeded). Only the first non-attached-picture video
stream is encoded; other video streams are copied. HDR (PQ/HLG transfer) follows `hdr`.

### Encoders (`src/media/encoders.rs`)
Built-in table of encoders per codec in preference order (hardware first, software last)
with default args. Detection: for each candidate listed by `ffmpeg -encoders`, run a
one-frame test encode; keep those that succeed. Worker reports usable encoders on claim;
server picks the first worker encoder matching the job's target codecs (software only if
`allow_software`). Server sends the resolved args (defaults merged with config).

### Command builder (`src/media/command.rs`)
Builds the ffmpeg argument list from JobPlan + chosen encoder: `-map 0:i` per kept stream,
`-c copy`, per-output-stream encoder and pixel format, color tags, `-tag:v hvc1` for
HEVC in mp4/mov, processed tag in metadata, `-progress pipe:1`.

### Verify (`src/media/verify.rs`)
Probes output: duration within `max(1s, 0.5%)` of source; stream counts per type match
plan; encoded video codec matches target; for encodes, output size must be at least
`min_savings_percent` smaller. Failing size check marks file `skipped: not smaller`.

### Server (`src/server/`)
- `db.rs`: SQLite. `files(path PK, size, mtime, status, reason, updated_at)`,
  `jobs(id, path, library, arr_name, arr_id, kind, plan_json, status, worker, encoder,
  attempts, lease_expires, progress, error, source_size, source_mtime, created_at,
  updated_at)`.
- `scanner.rs`: walks libraries; skips excluded, too-young, unchanged-fingerprint files;
  probes, looks up original language, plans, enqueues.
- `api.rs`: bearer auth. `POST /api/claim`, `POST /api/jobs/{id}/heartbeat`,
  `GET /api/jobs/{id}/source` (range-capable), `PUT /api/jobs/{id}/result`,
  `POST /api/jobs/{id}/complete`, `POST /api/jobs/{id}/fail`, `POST /api/scan`,
  `GET /api/jobs`.
- `webhook.rs`: `POST /webhook/{arr_name}`, auth via `?token=` or basic auth password.
  Handles `Download` (Radarr `movieFile.path`; Sonarr `episodeFile(s).path` or
  series path + relative path), ignores `Test` and others.
- `finalize.rs`: check source fingerprint unchanged, verify, move original to trash,
  move output into place (rename; cross-device falls back to copy + rename), record new
  fingerprint, trigger arr rescan + Jellyfin `/Library/Media/Updated`.
- `janitor.rs`: expire leases (requeue or fail after `max_attempts`), purge trash.

### Worker (`src/worker/`)
Loop per slot: claim -> fetch source (http download to scratch, or direct path) -> run
ffmpeg with progress -> deliver output (http upload, or direct write to staging) ->
complete. Heartbeat task extends lease and carries progress during the whole job.
Scratch cleaned on success and failure.

### CLI (`src/main.rs`)
`run -c config.json`, `schema`, `plan <file> [-c config] [--profile p] [--original-lang l]`
(local dry-run), `encoders [-c config]`, `scan [--path p] [--dry-run]` and `jobs` (call the
running server's API).

### External APIs (verified against source)
- Radarr/Sonarr v3 `GET {api_base}/movie` / `/series` (and `/{id}`): `path`,
  `originalLanguage {id, name}`.
- Rescan: `POST {api_base}/command` with `RescanMovie{movieId}` / `RescanSeries{seriesId}`.
- Jellyfin: `POST /Library/Media/Updated` `{Updates:[{Path, UpdateType:"Modified"}]}`,
  header `Authorization: MediaBrowser Token="<key>"`.
- Arr container paths differ from server paths: per-arr `path_map`.

## Error handling

- Worker crash or network loss: lease expires, job requeued, `attempts` incremented; fails
  permanently after `max_attempts`.
- ffmpeg failure: worker reports `fail` with stderr tail; counts as an attempt.
- Source changed during processing: output discarded, file re-scanned later.
- Verification failure: output discarded, original untouched, file marked with reason.
- Arr/Jellyfin unreachable: original-language lookup returns unknown (audio untouched);
  rescan failures are logged, not fatal.

## Testing

- Unit: language matching, profile inheritance, planner rules (audio rule truth table,
  subtitles, forced, untagged, video thresholds, DV/HDR), command builder, webhook parsing.
- Integration: generate a sample MKV with ffmpeg (lavfi video + jpn/eng/und audio + subs),
  run server + worker in-process against a mock Radarr, assert the file is replaced,
  dropped tracks are gone, original is in trash.

## Revisions after review (these override earlier sections)

1. **Finalize order, no missing-file window.** (a) Move staged output to a temp name in the
   target directory and fsync. (b) Back up the original into `trash/<job_id>/<name>` using a
   hard link, or a copy when crossing filesystems; the original stays in place. (c) Atomically
   rename temp over target (or to the new path when the extension changes, then remove the
   original). A crash in `finalizing` re-runs these idempotent steps on startup. Scanner skips
   staging and trash dirs.
2. **Lease fencing.** Claim returns a `lease` token required on every job call. Uploads go to
   `staging/<job_id>-<lease>.part`. Complete checks uploaded size. The janitor never touches
   `finalizing`. A unique index allows one active job per path.
3. **Source changes.** Heartbeat re-stats the source; if missing or changed the job is cancelled.
   Finalize re-checks the fingerprint immediately before the rename.
4. **No encode loops.** Sources already in a target codec are never re-encoded. Encode outputs
   get the processed tag (`-movflags use_metadata_tags` for mp4/mov). `files` stores the final
   fingerprint, and unchanged files are skipped.
5. **HDR/DV.** `hdr: skip` is the default. DV is detected via the DOVI side data or the
   `dvh1`/`dvhe` codec tag. Interlaced sources are not encoded unless `encode_interlaced`.
6. **Arr unreachable** gives a transient skip that is not recorded, so the next scan retries.
   An original language of `Unknown`/`Any`/`Original`, or one that matches no track, leaves
   audio untouched.
7. **A failed `original` gate suppresses all audio changes**, including `drop`.
8. **Output containers** limited to mkv/mp4/m4v/mov. Other sources need `output_extension`
   or are skipped with a reason.
9. **Command builder:** `-map_chapters 0 -map_metadata 0 -max_muxing_queue_size 9999`; the
   first kept audio track becomes default if the default track was dropped; per-stream options
   use output indices.
10. **Not smaller:** the encode output is discarded. If the plan also dropped tracks, a
    remux-only job is queued and its output is tagged so encoding is not retried.
11. **Verify tolerances** are configurable (`verify.duration_tolerance_secs`, `..._percent`).
12. **Webhook jobs** wait for `min_file_age_secs` before probing. Basic-auth password is the
    preferred webhook auth; `?token=` stays supported.

Rejected review items: cutting direct transport, drop lists, language overrides, extra
thresholds, and output_extension. The user explicitly wants these configurable.

## Out of scope (MVP)

Web UI, ordered match rules, resumable transfers, per-worker schedules, restore command,
multiple video encodes per file.
