# Deploying iolite-server

Two ways to run it: Docker Compose (the server and Caddy), or the binary under systemd behind Caddy. In both cases Caddy handles TLS. The server needs a domain that points to the machine, and ports 80 and 443.

Choose the domain with care. It ends up in the public list of relays of every user, and changing it later means that each of them has to sign a new one.

## Docker Compose

1. Copy `compose.yaml` and `Caddyfile` to the machine.
2. In `compose.yaml`, set your domain at the top and your address in `IOLITE_SERVER_CONTACT`.
3. Start everything: `docker compose up -d`. The first start makes the keys.

`docker compose logs iolite-server` then shows the address of each service. `https://<your domain>/healthz` answers `ok`.

To update, run `docker compose pull && docker compose up -d`.

The image is built for `linux/amd64` and `linux/arm64`, and runs as a non-root user on a distroless base. `latest` and `X.Y.Z` follow the `vX.Y.Z` release tags, `main` follows the `main` branch, and `sha-<commit>` pins a single build.

The main settings come from `IOLITE_SERVER_*` variables, listed at the top of [config.example.toml](../config.example.toml). For the others, mount your own file at `/etc/iolite-server/config.toml`, with `data_dir = "/data"` and `listen = "0.0.0.0:8080"`.

## systemd

1. Build the binary (`cargo build --release`, which needs a C compiler) and copy `target/release/iolite-server` to `/usr/local/bin/`.
2. Copy `systemd.toml` to `/etc/iolite-server/config.toml` and edit it.
3. Copy `iolite-server.service` to `/etc/systemd/system/`, then run `sudo systemctl enable --now iolite-server`. The data goes to `/var/lib/iolite-server`.
4. Put Caddy in front with `Caddyfile` and your domain (`IOLITE_DOMAIN`).

## Another reverse proxy

It has to pass websockets, to leave the paths as they are, and to set `X-Forwarded-For` itself rather than trust the one it receives. Turn its access logs off: they would hold the addresses of the users, and the path of a callback is enough to send messages to a device.

## Backup

`backup` writes the keys, the registrations, the push subscriptions and the requests to vanish to a single file. It can run while the server does. It leaves the messages out on purpose: a backup would keep them past their time.

```sh
umask 077   # the file holds the keys
docker compose exec -T iolite-server /usr/local/bin/iolite-server --config /etc/iolite-server/config.toml backup > iolite-backup.jsonl
```

With systemd: `sudo iolite-server --config /etc/iolite-server/config.toml backup > iolite-backup.jsonl`.

`restore` reads one into an empty data folder, before the first start:

```sh
docker compose run --rm -T iolite-server restore < iolite-backup.jsonl
docker compose up -d
```

With systemd: `sudo iolite-server --config /etc/iolite-server/config.toml restore < iolite-backup.jsonl`, then start the service.

It says how many events it restored. If it fails, do not start the server: it would make new keys.

Keep the backup private. With the keys and a callback, one can read where a device gets its messages. Without the keys, the callbacks stop working and each app has to subscribe again: that is why the server refuses to make new ones next to data that older keys made.

## Monitoring

- `GET /healthz` answers 200 while the server works, and 503 when the relay cannot read its events.
- `GET /metrics` serves Prometheus metrics once `metrics_token` (or `IOLITE_SERVER_METRICS_TOKEN`) is set. Give Prometheus the token with `authorization: { credentials: <token> }`. The counts are for the whole server, never for a user.
- The log names a push server or a push service that fails, by its host and the status only.
- The events of the relay take 32 GB at most. Keep that much free on the disk, and watch the size of `relay/`: nothing limits yet how many bytes one sender can store, and a full relay takes no more messages.
