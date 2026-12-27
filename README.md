# gm_express_service

A self-hosted Rust backend for [gm_express](https://github.com/CFC-Servers/gm_express). When you broadcast a message in Garry's Mod, the game server uploads it once. Each player gets a transfer ID and downloads a copy from here.

## Setup

In [`.env`](.env), set `GM_EXPRESS_ALLOWED_IPS` to the IP your game server connects from. For multiple servers, separate the addresses with commas.

```sh
docker compose up -d --build
```

By default, Docker publishes port `3000` on all interfaces. You can change this with `API_HOST` and `API_PORT`.

Point the addon at your service in `server.cfg`. Use a hostname and port without `http://`:

```cfg
express_domain "express.example.org:3000"
express_domain_cl ""
```

Leave `express_domain_cl` empty if players can use the same address. If your game server connects over a private network, put the public hostname in `express_domain_cl`. Both addresses must point to the same instance.

### Updates and restarts

Run the same Compose command after pulling changes. If you only edited `.env`, you can skip `--build`.

Restarts clear all transfers and tokens, so it's best to update just before a map change. If you restart mid-game, run `lua_run express.Register()` in the GMod server console to get fresh tokens. Cached transfer IDs will still be invalid.

## Storage and limits

The service streams each upload to a temporary file. Docker stores these files in a volume by default. Linux handles caching, so multiple players can download the same file without necessarily reading it from disk each time.

The files are anonymous and won't show up in `ls` or `du` on Linux. Cleanup closes each file once it expires and the last download finishes.

To keep uploads on a specific drive, set `GM_EXPRESS_DATA_DIR` to an absolute path on the host. Create the directory first so the container can write to it:

```sh
sudo install -d -o 10001 -g 10001 -m 0700 /srv/gm-express/data
```

Uploads expire after 5 minutes, but [the addon can reuse an ID for 15 minutes](https://github.com/CFC-Servers/gm_express/blob/main/lua/gm_express/sh_helpers.lua). If you get a `404` when sending the same data again, try `GM_EXPRESS_EXPIRATION=1200` and allow enough disk space for 20 minutes of uploads.

In [`.env`](.env), enter times in seconds and sizes in bytes. `GM_EXPRESS_CONTAINER_MEMORY` uses Docker's size syntax (`512m`).

| Setting | Default | Description |
|---|---:|---|
| `GM_EXPRESS_EXPIRATION` | 5 min | Time to keep a completed upload |
| `GM_EXPRESS_TOKEN_EXPIRATION` | 24 h | Token lifetime. The addon registers once a day. |
| `GM_EXPRESS_CLEANUP_INTERVAL` | 30 s | Time between cleanup runs |
| `GM_EXPRESS_UPLOAD_TIMEOUT` | 5 min | Time allowed to finish an upload |
| `GM_EXPRESS_MAX_DATA_BYTES` | 100 MiB | Maximum upload size |
| `GM_EXPRESS_MAX_DISK_BYTES` | 5 GiB | Disk quota, including uploads in progress |
| `GM_EXPRESS_MAX_FILES` | 4096 | Total transfers, including uploads in progress |
| `GM_EXPRESS_BUFFER_BYTES` | 64 KiB | I/O block size |
| `GM_EXPRESS_MAX_UPLOADS` | 32 | Concurrent uploads |
| `GM_EXPRESS_MAX_DOWNLOADS` | 128 | Concurrent downloads |
| `GM_EXPRESS_CONTAINER_MEMORY` | 512 MiB | Docker memory limit, including the Linux page cache |

The addon also checks `express._maxDataSize` before uploading. If you send more than 24 MiB, check the limit in your copy of `lua/gm_express/sh_init.lua`.

## Behind a reverse proxy

The service checks the connecting IP for `/v1/register` and `/v1/stats` and ignores `X-Forwarded-For`. If you allow the proxy's IP, restrict both paths at the proxy first. Otherwise, anyone who can reach the proxy can register.

For nginx, put these settings in the `location` block that handles transfers. URLs contain tokens, so keep them out of access logs.

```nginx
client_max_body_size 100m;
proxy_http_version 1.1;
proxy_request_buffering off;
proxy_buffering off;
access_log off;
```

## Running without Docker

Tested with Rust 1.96 on 64-bit Linux. The binary reads its settings from the environment. To use the same `.env` as Docker Compose:

```sh
cargo build --locked --release
set -a
. ./.env
set +a
ulimit -n 16384
./target/release/gm-express-service
```

The default storage directory is `./data`. Each transfer on disk uses one file descriptor. With systemd, use `EnvironmentFile` to load `.env`, give the service user write access to `GM_EXPRESS_DATA_DIR`, and set `LimitNOFILE` high enough for both files and connections.

To run the tests: `cargo test --locked`.
