# Aurarr

A small, headless Tdarr alternative. One binary, one JSON config. It does three things:

- drops audio tracks that are not in the movie/series' original language (asked from Radarr/Sonarr),
- drops subtitle tracks you do not want,
- re-encodes oversized video with whatever GPU encoder a worker has (NVENC, VideoToolbox, QSV, AMF, VAAPI), with software fallback if you allow it.

Originals are moved to a trash folder and kept for `retention_days`. Nothing changes unless a rule says so. Audio is only touched when the arr knows the original language and a track matches it.

## How it fits together

```
 Radarr/Sonarr ──webhook──▶ server (Linux, Docker) ◀──HTTP──▶ worker (Windows, NVIDIA)
                            scan, queue, replace     ◀──HTTP──▶ worker (Mac, VideoToolbox)
 Jellyfin ◀──── "file changed" ─┘
```

The config decides what a process does:

| Config has | Process runs |
|---|---|
| `server` | scanner, queue, HTTP API, file replacement, arr/Jellyfin notifications |
| `worker` | claims jobs from a server, runs ffmpeg |
| both | both, in one process |

Workers do not need the media mounted: they download the source over HTTP and upload the result.

## Quick start

The examples use the common single-mount layout: one host folder (`/srv/data`) mounted as `/data` in every container, with media under `/data/media/movies`, `/data/media/tv`, `/data/media/anime`. If yours differs, adjust the paths and see [Path maps](docs/configuration.md#path-maps).

### 1. Server (Docker Compose)

On the Linux box:

```sh
git clone https://github.com/tinyjettyapps/aurarr.git && cd aurarr
cp .env.example .env                 # set PUID/PGID (run `id`) and DATA_ROOT
mkdir config                         # create it yourself so it is owned by PUID, not root
cp examples/server.json config/config.json
```

Edit `config/config.json`:

- `token`: replace with the output of `openssl rand -hex 32`. Every worker config uses the same value. To keep it out of the file, delete `token` and set `AURARR_TOKEN` in `.env` instead.
- `arrs.*.url`, `arrs.*.api_key`: in Radarr/Sonarr, Settings, General, API Key.
- `jellyfin`: Dashboard, API Keys. Remove the block if you do not use Jellyfin.
- `libraries`: one entry per media folder, with the arr that manages it.
- `profiles`: what to keep. The example keeps original-language audio and original + English subtitles, and re-encodes to HEVC when a file is above 4 GB per hour.

Then:

```sh
docker compose build
docker compose run --rm aurarr check -c /config/config.json
docker compose up -d
docker compose logs -f
```

On first start it scans every library (`scan.on_start: "first_run"`). Files are planned and queued; nothing changes until a worker processes them.

Radarr, Sonarr or Jellyfin in Docker on the same host: either use the host IP (as the example does), or uncomment `networks` in `compose.yaml` and use container names (`http://radarr:7878`). `examples/docker/compose-arr-stack.yaml` is a complete stack with Radarr, Sonarr, Jellyfin and this server.

### 2. See what it would do

Before starting a worker, check a few files:

```sh
docker compose exec aurarr aurarr plan "/data/media/movies/Some Movie (2020)/Some Movie.mkv" -c /config/config.json
docker compose exec aurarr aurarr jobs -c /config/config.json
```

`plan` prints every stream and what would happen to it. It changes nothing.

### 3. Workers

Each worker needs ffmpeg 5.0 or newer and the binary, built with `cargo build --release` (Rust from [rustup.rs](https://rustup.rs)).

**Windows (NVIDIA)**

1. Install ffmpeg: a full build from gyan.dev or BtbN (includes NVENC, QSV, AMF), e.g. into `C:\ffmpeg`.
2. Copy `target\release\aurarr.exe` and `examples\worker-windows.json` (renamed to `worker.json`) into `C:\aurarr\`. Set `server_url`, `token`, `scratch_dir`, `ffmpeg_path`.
3. Test: `C:\aurarr\aurarr.exe encoders -c C:\aurarr\worker.json` lists the encoders that work.
4. Run it in a console with `aurarr.exe run -c worker.json`, or install it as a startup task from an elevated PowerShell:
   ```powershell
   powershell -ExecutionPolicy Bypass -File examples\windows\install-worker.ps1
   ```
   The task runs as SYSTEM at boot, restarts on failure, and logs to `C:\aurarr\worker.log`.

**macOS (Apple Silicon)**

1. `brew install ffmpeg` (includes VideoToolbox).
2. Install the binary and config, then set `server_url` and `token`:
   ```sh
   sudo cp target/release/aurarr /usr/local/bin/
   mkdir -p ~/.config/aurarr && cp examples/worker-mac.json ~/.config/aurarr/worker.json
   ```
3. Test: `aurarr encoders -c ~/.config/aurarr/worker.json`.
4. Run it at login with launchd. Replace `YOU` in `examples/macos/com.aurarr.worker.plist`, then:
   ```sh
   cp examples/macos/com.aurarr.worker.plist ~/Library/LaunchAgents/
   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.aurarr.worker.plist
   tail -f ~/Library/Logs/aurarr-worker.log
   ```
5. If the log shows `No route to host` for a LAN server, allow `aurarr` under System Settings > Privacy & Security > Local Network, then `launchctl kickstart -k gui/$(id -u)/com.aurarr.worker`. A process started by launchd does not inherit Terminal's permission. Replacing the binary can ask again.

Workers can come and go. A job held by a worker that disappears is requeued after `lease_secs`.

### 4. Webhooks

In Radarr and Sonarr: Settings, Connect, add Webhook.

- Triggers: On Import, On Upgrade
- Method: POST
- URL: `http://SERVER_IP:8790/webhook/radarr?token=YOUR_TOKEN`. The last path segment is the arr's name under `arrs` (`sonarr` for Sonarr). Instead of `?token=` you can put the token in the webhook's password field.

New and upgraded files are processed once they are `min_file_age_secs` old (default 10 minutes). Without webhooks, the scheduled scan picks them up.

## Example configs

| File | Use |
|---|---|
| `compose.yaml`, `.env.example` | Server in Docker |
| `examples/server.json` | Server for that compose file: four libraries, three profiles, Radarr, Sonarr, Jellyfin |
| `examples/server-minimal.json` | Smallest useful server: one Radarr library, audio and subtitle cleanup only |
| `examples/worker-windows.json` | Windows NVIDIA worker over HTTP |
| `examples/worker-mac.json` | Apple Silicon worker over HTTP |
| `examples/all-in-one.json` | Server and worker in one native process on a machine that has the media and a GPU (`transport: direct`) |
| `examples/docker/compose-arr-stack.yaml` | Radarr, Sonarr, Jellyfin and this server in one stack |
| `examples/macos/*.plist`, `examples/windows/*.ps1` | Run a worker as a background service |

Every field and its default: [docs/configuration.md](docs/configuration.md), including profile recipes.

## Commands

```sh
aurarr run -c config.json                 # run whatever roles the config defines
aurarr check -c config.json               # validate config, print roles
aurarr schema > config.schema.json        # JSON schema for editor completion
aurarr encoders -c config.json            # test-encode and list working encoders on this machine
aurarr plan /path/file.mkv -c config.json [--profile anime] [--original-lang Japanese]
                                              # show streams and what would happen; changes nothing
aurarr scan -c config.json [--path DIR] [--dry-run] [--force]
aurarr jobs -c config.json [--status running] [--limit 50]
aurarr stats -c config.json [--jobs 20]    # space saved per library and kind; --jobs lists recent jobs
```

`scan`, `jobs` and `stats` talk to the running server: the local one if the config has `server`, otherwise the worker's `server_url`. In Docker, prefix them with `docker compose exec aurarr` and use `-c /config/config.json`.

## Triggers

All three can be used together, and each can be turned off.

- **Webhook** (`webhooks_enabled`): see above.
- **Schedule**: `scan.interval_minutes` (default every 6 hours) and `scan.on_start` (default `first_run`).
- **Manual**: `aurarr scan`.

A file is re-evaluated only when its size or modification time changes, or with `--force`. Unchanged files cost one `stat` per scan.

## What happens to a file

1. Scan: ffprobe, ask the arr for the original language, build a plan. Nothing to do: recorded as skipped. Files with other hard links (still seeding) wait until those are gone, unless the profile sets `"hardlinked": "replace"`.
2. A worker claims the job and holds a lease, renewed by heartbeats. If the source changes while it works, the job is cancelled. If the worker disappears, the job is requeued after `lease_secs`.
3. The output is staged on the server and checked with ffprobe: expected stream counts, duration within tolerance, size savings for encodes. A failed check of an encode requeues the job; a failed stream copy fails at once, since a retry would produce the same file.
4. Replacement: the original is hard-linked (or copied) into `trash/<job id>-<lease>/`, the output is renamed into place with the original's permissions, and the arr and Jellyfin are told to rescan. A crash at any point is recovered at the next start.
5. The trash entry is deleted after `retention_days`. To restore, copy it back from `trash/<job id>-<lease>/` (`jobs` shows the job id).

Staged outputs from crashed or failed jobs are removed at server start and every hour. Worker scratch folders are removed at worker start.

## Troubleshooting

| Symptom | Cause |
|---|---|
| Plan says `audio untouched: original language unknown or not present` | The arr has no original language for the item, the library has no `arr`, the arr's paths differ from the server's (set `path_map`), or no audio track is tagged with that language |
| Warning `on another mount point than the library` | `staging_dir`/`trash_dir` are on another mount, so replacements copy instead of rename. See [Storage layout](docs/configuration.md#storage-layout) |
| Worker logs `no working encoders found` | Run `aurarr encoders -c worker.json`. Check `ffmpeg_path` and GPU drivers |
| Replaced files owned by root | Set `PUID`/`PGID` in `.env` to the media owner |
| Webhook returns 401 / 404 | Wrong or missing token / the URL's arr name is not under `arrs` |
| A file is never retried after a failure | Failed and unreadable files are retried only when they change, or with `scan --force --path FILE` |

## Limitations

- No web UI. Use `jobs` and the logs.
- No prebuilt binaries or published image yet; build from source.
- If a replaced file cannot be deleted after a container change (e.g. `X.avi` to `X.mkv`), the job still completes and the server logs a warning; delete the old file by hand.
- HDR10+ dynamic metadata and Dolby Vision RPUs are not preserved by re-encoding, hence the defaults.
- PGS subtitles cannot go into MP4/MOV, and VobSub (DVD) subtitles cannot go into M4V; such files are skipped unless `output_extension` is `mkv`. MP4 `mov_text` subtitles are converted to SRT when the output is MKV. Data streams (e.g. GoPro telemetry) can only be carried into `.mov`; with `keep_data_streams` on (the default), files with such streams are skipped for other output containers. MP4/MOV chapter and timecode tracks are rebuilt from the chapters and timecode tag, never copied.
- Symlinked files are skipped (the original could not be kept in trash). Files inside symlinked folders are processed.
- A failing worker backs off exponentially (up to 32x `poll_secs`) so it does not exhaust every job's `max_attempts`.
- A worker's startup test encode uses the built-in encoder arguments. A broken server-side `encoders` override shows up as failed jobs, not at worker startup.
