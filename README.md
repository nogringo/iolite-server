# iolite-server

The server for [iolite](https://github.com/nogringo/iolite), a private messenger on Nostr: an inbox relay, a push server, a scheduler, a file server and a TURN server for calls, in one program behind one domain. It carries messages and files from one device to another and forgets them after four weeks. Its relay also keeps the data that apps store for their users, until they delete it.

Nothing in it is specific to iolite. Any Nostr app that sends private messages (NIP-17) can write to its users, and any app can use its push server, its scheduler and its file server. Each of the five can be turned off.

## Highlights

- **No accounts.** Someone has an inbox here as soon as their list of message relays (kind 10050) names this relay, and loses it when the list no longer does.
- **Each message is shown to its recipient only.** They have to prove who they are (NIP-42). Queries, live subscriptions, counts and negentropy all follow this rule.
- **The recipient deletes for good.** A message they deleted cannot come back, its sender cannot delete it, and is not told that it is gone.
- **Messages do not stay.** They go 30 days after their date, or earlier when they carry an expiration.
- **Keeps the data of apps.** What an app stores for its user (NIP-78), such as the encrypted history that iolite gives to a new device, stays until its author deletes it. Nobody else can read it.
- **Wakes phones without Google.** The relay follows [NIP-9a](https://github.com/nostr-protocol/nips/pull/2194), and [nostr-push-server](https://github.com/nogringo/nostr-push-server) turns its calls into Web Push, for [UnifiedPush](https://unifiedpush.org) and browsers. An operator who holds the key of an iOS or macOS app, as the one of iolite does, reaches it through Apple too (`[push.apns]` in the configuration). Inside this server, a message goes from one to the other without leaving the program.
- **Sends messages later.** [scheduler-dvm](https://github.com/nogringo/scheduler-dvm) holds a signed message until its time, then publishes it. One for someone who has an inbox here never leaves the program.
- **Keeps encrypted files, and nothing else.** A file is open to who has its link, or to its recipients alone. It goes 28 days after its upload, or when they delete it.
- **Carries the calls that find no way.** Two devices whose networks keep them apart, or one that hides its address from the other, go through it. It cannot hear them.
- **Easy to host.** One container next to Caddy, a domain and an address to set. The keys are made at the first start.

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
| `wss://<domain>/scheduler` | The scheduler, and its NIP-11 document. Its [README](https://github.com/nogringo/scheduler-dvm#readme) describes the requests. The log shows its address, an `nprofile`, at the start |
| `https://<domain>/upload`, `/<sha256>` | The file server |
| `https://<domain>/turn` | Credentials for the TURN server, which listens on port 3478 of the domain, in UDP and in TCP |
| `https://<domain>/icon.png` | The icon that the relay gives in its NIP-11 document |
| `https://<domain>/healthz`, `/metrics`, `/admin` | For the operator |

## What the relay takes

| Kind | Condition | Who can read it |
| --- | --- | --- |
| 10050, list of message relays | It names this relay, or replaces one that did | Everyone |
| 1059, gift wrap | It has one recipient, who has an inbox here, and a date of less than 30 days ago | Its recipient |
| 21059, step of a call ([NIP-AC](https://github.com/nostr-protocol/nips/pull/2301)) | It has one recipient, who has an inbox here, and a date of less than a minute ago | Its recipient |
| 78 and 30078, data of an app | None: its author needs no inbox here, and it may have any date in the past | Its author |
| 5, deletion | Its author has an inbox, messages or data here, or it names data in a `k` or an `a` tag | Its author |
| 30390, push subscription | Its author has an inbox here, and its callback answers a challenge | Its author |
| 62, request to vanish | It names this relay, or all of them | Its author |

It refuses everything else, and says why. Senders never have to authenticate: the relay would learn who writes to whom.

Ask for your messages with `{"kinds": [1059]}`, with 21059 next to it for the calls, and for the other kinds in filters of their own. A filter that mixes kinds with different readers is refused.

A kind 21059 is ephemeral: it goes to who listens and to the devices whose push subscription asks for it, and never reaches the disk. The relay keeps it in memory for a minute, for a phone that a push wakes, since the offer of a call is too large for a push.

Data stays until its author deletes it, replaces it (kind 30078), or until it expires. Its deletions stay too, so that it does not come back from a device that did not hear of them. Such a device gets `duplicate:` when it sends the data again, as does one that sends an older version of a kind 30078.

A request to vanish deletes what was there until its date. Who made it can come back later with a new list. A message dated before the request is then refused, and its sender is told.

Past a number of bytes a day, the relay answers `rate-limited:` to an address that sends too much, or for a recipient who receives too much. When it is full, it answers `error:` until older messages go. Messages and data have each their limits, so that one never takes the room of the other. Senders can try again later in each case.

## What the file server takes

It speaks [Blossom](https://github.com/hzrd149/blossom): `PUT` and `HEAD /upload`, `GET` with ranges, `HEAD` and `DELETE /<sha256>`. Uploads need a kind 24242 (BUD-11) with the hash of the file in an `x` tag, signed by any key. The upload decides who can read the file:

| | By link | For its recipients |
| --- | --- | --- |
| Upload | No `p` tag | Their pubkeys in `p` tags, 50 at most |
| `GET` and `HEAD` | Open to all | A `get` token of one of them. Others get the 404 of a file that is not there, the sender included |
| `DELETE` | The key that uploaded it | Each one for themselves. The file goes when nobody is left |

| Refusal | When |
| --- | --- |
| 415 | Its type is not `application/octet-stream`, or it starts as a known format or as text: an encrypted file looks like noise |
| 413 | It is over 100 MB |
| 429 | The address sent 1 GB in a day |
| 507 | The server is full |

`X-Reason` says why. Files are served as attachments that no browser runs, and are not meant to be cached.

## What the TURN server carries

It is off until its ports are open: see [deploy/README.md](deploy/README.md#calls). It then serves who has an inbox here. The NIP-11 document of the relay names its page in a `turn` field, which is not part of NIP-11:

```json
{"turn": "https://<domain>/turn"}
```

`GET /turn` takes a kind 27235 (NIP-98) signed by the identity, and answers what WebRTC takes as `iceServers`:

```json
{
  "iceServers": [
    {
      "urls": ["turn:<domain>:3478?transport=udp", "turn:<domain>:3478?transport=tcp"],
      "username": "...",
      "credential": "..."
    }
  ],
  "ttl": 600
}
```

| Refusal | When |
| --- | --- |
| 401 | The signature is missing, wrong, or more than a minute old |
| 403 | Its author has no inbox here, or is blocked |
| 429 | The author used what one person may in a day, 10 GB by default |
| 503 | The server does not know its own public address |

The credentials are random, stay in memory, and open relays for `ttl` seconds. A call that began goes on after that. A relay reaches public IPv4 addresses alone, never the network of the server, and one person has 24 of them at most.

## Privacy

- **The relay learns** who receives messages, when, and their size. While someone is connected, it also sees the address they come from. It does not learn who wrote a message, nor what it says.
- **The relay learns** which key signs the data of an app, how much there is and when it changes. It does not check that this data is encrypted: that is up to the app. When a key signs nothing but data, as in iolite, only the address it comes from ties it to the person who gets the messages.
- **The push server learns** the endpoint of a device and the messages it carries to it, and so the identity they are for. It writes none of it to disk.
- **The scheduler learns** who a message to send later is for and when it goes out. iolite signs each request with a key made for it, so the scheduler does not learn who wrote it.
- **The file server learns** the size of a file, and who it is for unless it goes by link. It does not learn what it is.
- **The TURN server learns** who asks for credentials, the addresses of both ends of a call it carries, when, and how much goes through. It does not learn what is said nor shown: WebRTC encrypts it from one device to the other.
- **The operator could tie all this together**, and could tie a sender to a recipient by their addresses and times. The server never writes an address, in its log or elsewhere, except those its operator blocks. The proxy in front of it should not either. This is a promise, not a protection: someone who does not want to rely on it can host their own.

The server only calls push servers and push services on public addresses over https, and other relays on public addresses. It checks the address it really connects to, and follows no redirect, so it cannot be used to reach the network it runs in.

## Development

```sh
cargo test
```

The tests run the whole server on loopback, with clients that speak the protocol over websockets, a push service that decrypts what a device gets, files sent over HTTP, and calls through the TURN server.

The relay is built on `LocalRelay` of [nostr-sdk](https://github.com/nostrdevkit/nostr), from the fork that [scheduler-dvm](https://github.com/nogringo/scheduler-dvm) carries: its rules need to know who a connection authenticated as, which [no release gives yet](https://github.com/nostrdevkit/nostr/issues/1518).

## License

[MIT](LICENSE)
