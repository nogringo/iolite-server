# iolite-server

The server for [iolite](https://github.com/nogringo/iolite), a private messenger on Nostr: an inbox relay and a push server, in one program behind one domain. It carries messages from one device to another and forgets them after 30 days.

Nothing in it is specific to iolite. Any Nostr app that sends private messages (NIP-17) can write to its users, and any app can use its push server.

## Highlights

- **No accounts.** Someone has an inbox here as soon as their list of message relays (kind 10050) names this relay, and loses it when the list no longer does.
- **Each message is shown to its recipient only.** They have to prove who they are (NIP-42). Queries, live subscriptions, counts and negentropy all follow this rule.
- **The recipient deletes for good.** A message they deleted cannot come back, its sender cannot delete it, and is not told that it is gone.
- **Nothing stays.** Messages go 30 days after their date, or earlier when they carry an expiration.
- **Wakes phones without Google.** The relay follows [NIP-9a](https://github.com/nostr-protocol/nips/pull/2194), and [nostr-push-server](https://github.com/nogringo/nostr-push-server) turns its calls into Web Push, for [UnifiedPush](https://unifiedpush.org) and browsers. Inside this server, a message goes from one to the other without leaving the program.
- **Easy to host.** One container next to Caddy, a domain and an address to set. The keys are made at the first start.

A scheduler for messages to send later and a server for encrypted files are planned.

## Running your own

[deploy/compose.yaml](deploy/compose.yaml) runs the server behind Caddy, which handles TLS. Copy it with its [Caddyfile](deploy/Caddyfile), set your domain and your address in it, then:

```sh
docker compose up -d
```

[deploy/README.md](deploy/README.md) covers systemd, other reverse proxies, backups and monitoring. [config.example.toml](config.example.toml) lists every setting.

### On your own machine

Requires Rust and a C compiler.

```sh
cp config.example.toml config.toml
IOLITE_SERVER_DOMAIN=127.0.0.1:8080 IOLITE_SERVER_HTTPS=false cargo run --release run
```

The relay is then at `ws://127.0.0.1:8080`. Without https, the server also calls push services and push servers in http and on private addresses: do not open it to others this way.

## Addresses

| Address | Service |
| --- | --- |
| `wss://<domain>` | The relay, and its NIP-11 document |
| `https://<domain>/push` | The push server: `/push/v1/info`, `/push/v1/subscriptions`, `/push/n/<token>`. Its [README](https://github.com/nogringo/nostr-push-server#using-it-from-an-app) describes them |
| `https://<domain>/healthz`, `/metrics` | For the operator |

## What the relay takes

| Kind | Condition | Who can read it |
| --- | --- | --- |
| 10050, list of message relays | It names this relay, or replaces one that did | Everyone |
| 1059, gift wrap | It has one recipient, who has an inbox here, and a date of less than 30 days ago | Its recipient |
| 5, deletion | Its author has an inbox or messages here | Its author |
| 30390, push subscription | Its author has an inbox here, and its callback answers a challenge | Its author |
| 62, request to vanish | It names this relay, or all of them | Its author |

It refuses everything else, and says why. Senders never have to authenticate: the relay would learn who writes to whom.

Ask for your messages with `{"kinds": [1059]}`, and for the other kinds in filters of their own. A filter that mixes kinds with different readers is refused.

A request to vanish deletes what was there until its date. Who made it can come back later with a new list. A message dated before the request is then refused, and its sender is told.

## Privacy

- **The relay learns** who receives messages, when, and their size. While someone is connected, it also sees the address they come from. It does not learn who wrote a message, nor what it says.
- **The push server learns** the endpoint of a device and the messages it carries to it, and so the identity they are for. It writes none of it to disk.
- **The operator could tie the two together**, and could tie a sender to a recipient by their addresses and times. The server never writes an address to its log, and the proxy in front of it should not either. This is a promise, not a protection: someone who does not want to rely on it can host their own.

The server only calls push servers and push services on public addresses over https, checks the address it really connects to, and follows no redirect, so it cannot be used to reach the network it runs in.

## Development

```sh
cargo test
```

The tests run the whole server on loopback, with clients that speak the protocol over websockets, and a push service that decrypts what a device gets.

The relay is built on `LocalRelay` of [nostr-sdk](https://github.com/nostrdevkit/nostr), from the fork that [scheduler-dvm](https://github.com/nogringo/scheduler-dvm) carries: its rules need to know who a connection authenticated as, which [no release gives yet](https://github.com/nostrdevkit/nostr/issues/1518).

## License

[MIT](LICENSE)
