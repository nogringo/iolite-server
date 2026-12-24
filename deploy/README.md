# Deploying iolite-server

Three ways to run it: Docker Compose (the server and Caddy), Docker Compose behind a reverse proxy that the machine already runs, or the binary under systemd behind Caddy. In each case the proxy handles TLS. The server needs a domain that points to the machine, and a proxy that answers on ports 80 and 443. The calls need [ports of their own](#calls).

Choose the domain with care. It ends up in the public list of relays of every user, and changing it later means that each of them has to sign a new one.

## Docker Compose

1. Copy `compose.yaml` and `Caddyfile` to the machine.
2. In `compose.yaml`, set your domain at the top and your address in `IOLITE_SERVER_CONTACT`.
3. Start everything: `docker compose up -d`. The first start makes the keys.

`docker compose logs iolite-server` then shows the address of each service, the one of the scheduler included, which apps need to use it. `https://<your domain>/healthz` answers `ok`.

To update, run `docker compose pull && docker compose up -d`.

The image is built for `linux/amd64` and `linux/arm64`, and runs as a non-root user on a distroless base. `latest` and `X.Y.Z` follow the `vX.Y.Z` release tags, `main` follows the `main` branch, and `sha-<commit>` pins a single build.

The main settings come from `IOLITE_SERVER_*` variables, listed at the top of [config.example.toml](../config.example.toml). For the others, mount your own file at `/etc/iolite-server/config.toml`, with `data_dir = "/data"` and `listen = "0.0.0.0:8080"`.

## Docker behind a reverse proxy you already have

When a proxy already holds ports 80 and 443 for other sites, run the server alone and add a site to that proxy. This `compose.yaml` replaces the one of this folder:

```yaml
services:
  iolite-server:
    image: ghcr.io/nogringo/iolite-server:latest
    restart: unless-stopped
    ports:
      - "127.0.0.1:8080:8080"
      # For the calls, open to the internet.
      - "3478:3478/udp"
      - "3478:3478/tcp"
      - "0.0.0.0:61000-61049:61000-61049/udp"
    environment:
      IOLITE_SERVER_DOMAIN: iolite.example.com
      IOLITE_SERVER_CONTACT: mailto:you@example.com
      IOLITE_SERVER_TRUST_PROXY_HEADERS: "true"
      IOLITE_SERVER_TURN: "true"
    volumes:
      - data:/data

volumes:
  data:
```

Keep `127.0.0.1` in front of the port 8080. Without it, anyone can reach the server around the proxy, and choose the address it sees in `X-Forwarded-For`. If 8080 is taken on the machine, change the first number only: `127.0.0.1:8081:8080`.

With Caddy, add this site to its Caddyfile, without access logs, then reload it:

```
iolite.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

For nginx and the others, see [Another reverse proxy](#another-reverse-proxy). A proxy that runs in a container does not reach the `127.0.0.1` of the machine: put both containers on the same Docker network, remove the line of the port 8080, and send the site to `iolite-server:8080`.

The logs, the updates and the backups work as with the other `compose.yaml`.

## systemd

1. Build the binary (`cargo build --release`, which needs a C compiler) and copy `target/release/iolite-server` to `/usr/local/bin/`.
2. Copy `systemd.toml` to `/etc/iolite-server/config.toml` and edit it.
3. Copy `iolite-server.service` to `/etc/systemd/system/`, then run `sudo systemctl enable --now iolite-server`. The data goes to `/var/lib/iolite-server`.
4. Put Caddy in front with `Caddyfile` and your domain (`IOLITE_DOMAIN`).

## Another reverse proxy

It has to pass websockets, to leave the paths as they are, to take request bodies of 101 MB (`client_max_body_size` in nginx), and to set `X-Forwarded-For` itself rather than trust the one it receives. Turn its access logs off: they would hold the addresses of the users, and the path of a callback is enough to send messages to a device.

## Calls

The TURN server (`[turn]`) carries the calls of those who have an inbox here, when the two devices do not reach each other or when one hides its address. The reverse proxy does not carry it: it needs the port 3478 in UDP and in TCP, and the ports 61000 to 61049 in UDP, open to the internet. Both `compose.yaml` publish them. Open them in the firewall of the machine too, and in the one of its host. Behind a router, forward them to the machine, under the same numbers.

- It is off by default. `IOLITE_SERVER_TURN`, or `enabled = true` in `[turn]`, turns it on. Leave it off when these ports stay closed: apps would wait for a server that does not answer.
- It works in IPv4. The server gives out the address its domain points to. When that is the one of a proxy such as Cloudflare, set the address of the machine as `address`.
- Each device of a call takes one to four of the 50 ports, so they are enough for some ten calls at once. For more, widen `ports`, and publish the same range. Docker starts a process for each published port, of about 2 MB.
- An hour of video is about 2 GB, that the machine receives then sends. `bytes_per_person` limits what one person uses in a day.

## Who runs it

Put your npub in `operator`, or in `IOLITE_SERVER_OPERATOR`, for the relay to say who runs it in its NIP-11 document. Apps such as iolite show it to people who choose where their messages arrive. It is public, and has nothing to do with `admins` nor with `contact`, which the relay never shows. Without it, the relay names nobody.

## Web admin

Put your npub in `admins`, or in `IOLITE_SERVER_ADMINS`, and restart the server. `https://<your domain>/admin` then opens with a Nostr extension in your browser, such as nos2x or Alby. It shows what the server holds and what fails, cancels a scheduled message or sends it again, and blocks a pubkey, an address or a network. It shows neither who the messages are for nor what they say.

A blocked pubkey has no inbox and no upload here. A blocked address reaches nothing but the admin. Behind a proxy, check that `trust_proxy_headers` is on before you block an address: without it, they all come from the proxy.

## Messages to send later

The server sends them to other relays from its own address, which tells these relays where they come from. `publish_proxy` sends them through Tor instead, or through another SOCKS5 proxy.

The scheduler does not announce itself: only who has its address can use it. `announce = true` publishes its profile on public relays, and takes the requests that come there.

## Backup

`backup` writes the keys, the registrations, the push subscriptions, the requests to vanish, the messages to send later and the list of who is blocked to a single file. It can run while the server does. It leaves the messages that arrived and the files out on purpose: a backup would keep them past their time.

The data that apps keep on the relay (kinds 78 and 30078) is not in it either. To keep it, stop the server and copy the `relay/` folder, which also has the messages: delete each copy once you have a newer one. Without that, a server that is restored starts with no data, and only the other relays of each user still have theirs.

Do not run two servers on the same backup: both would send the messages to send later.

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

- `GET /healthz` answers 200 while the server works, and 503 when a service does not, with a line that says which one.
- `GET /metrics` serves Prometheus metrics once `metrics_token` (or `IOLITE_SERVER_METRICS_TOKEN`) is set. Give Prometheus the token with `authorization: { credentials: <token> }`. The counts are for the whole server, never for a user.
- `turn_relays` next to `turn_relays_max` tells whether the ports of the calls run out, and `turn_bytes_total` what they carried.
- The log names a push server or a push service that fails, by its host and the status only.
- Both stores have a limit, after which they refuse what is new: `inbox_relay_stored_bytes` for the messages, `inbox_relay_data_stored_bytes` for the data of apps and `file_server_stored_bytes` tell how close they are, each next to the same name with `_max`. Data does not go by itself: when it nears its limit, raise `max_data_storage`. The admin warns from 80%.

## Disk

Keep free on the disk what the limits of [config.example.toml](../config.example.toml) allow: 60 GB for the relay, since its store can be larger than the 24 GB of messages and the 20 GB of data it holds, and 50 GB for the files. Lower `max_storage` in `[relay]` and `[files]`, and `max_data_storage` in `[relay]`, for a smaller disk. The messages to send later have no limit in all, only one per address: watch the size of `scheduler/`.
