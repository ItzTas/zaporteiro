# zaporteiro

zaporteiro is a router between [WuzAPI](https://github.com/asternic/wuzapi) and WhatsApp bots. It
receives each account's events on a webhook, queues them for the bots that your routes name,
forwards the bots' commands to WuzAPI within the limits you grant, and has an admin page protected
by a password. It is one binary with one Postgres 18 database.

What it does not do:

- It denies by default. An event reaches a bot only when an enabled route matches it, and a bot
  sends only where a grant allows it, or in the private chats of an open
  [direct session](#private-chats-for-a-limited-time). There is no fallback bot.
- It runs as one instance. Queues, admin sessions and the loaded routes live in the process, so a
  second instance on the same database would not see changes made in the first.
- It does not store events waiting for delivery. They are in memory, and a restart loses them.

Contents:

- [Running it](#running-it)
- [First steps in the admin page](#first-steps-in-the-admin-page)
- [Receiving deliveries](#receiving-deliveries)
- [Sending commands](#sending-commands)
- [Go bots](#go-bots)
- [Development](#development)

## Running it

You need Docker, Postgres 18 and a WuzAPI with a user that is already linked to WhatsApp. The shell
commands below are for bash or zsh.

### The image

Every push to `main` that passes the tests publishes `ghcr.io/itztas/zaporteiro` for amd64 and
arm64, tagged `latest` and `sha-` plus the short commit id.
[`deploy/compose.pi.yaml`](deploy/compose.pi.yaml) uses it. A fork publishes nothing until its
repository variable `PUBLISH_IMAGE` is `true`.

The examples below call the image `zaporteiro`. Build it from a checkout:

```sh
docker build -t zaporteiro .
```

### The two secrets

`SECRETS_KEY` is 32 random bytes in base64. It encrypts the WuzAPI tokens, webhook secrets and
signing secrets in the database. Keep a copy: with another key the router cannot read them and does
not start.

```sh
SECRETS_KEY=$(openssl rand -base64 32)
```

`ADMIN_PASSWORD_HASH` is an argon2 hash of the password of the admin page. The next command needs
the `argon2` program. It reads the password without showing it and passes it on standard input, so
the password does not enter the shell history or the process list. Choose a long password: the
login has no lockout, so anyone who reaches the page can keep guessing.

```sh
printf 'Admin password: '; stty -echo; IFS= read -r password; stty echo; echo; \
  ADMIN_PASSWORD_HASH=$(printf '%s' "$password" |
    argon2 "$(openssl rand -hex 16)" -id -k 19456 -t 2 -p 1 -e); \
  unset password
```

If you interrupt a prompt in bash, run `stty echo`.

The hash contains `$`. In a `.env` file that Compose reads, put it in single quotes, or Compose
takes parts of it for variables. `docker run --env-file` is different: it keeps quotes as part of
the value.

### Trying it from the image

This starts a Postgres and the router on their own network, with the two secrets from the shell
above. `change-me` is a password for a trial only.

```sh
docker network create zaporteiro-try
docker run -d --name zaporteiro-try-db --network zaporteiro-try \
  -e POSTGRES_USER=zaporteiro -e POSTGRES_PASSWORD=change-me -e POSTGRES_DB=zaporteiro \
  postgres:18-alpine
docker exec zaporteiro-try-db sh -c \
  'until pg_isready -q -h 127.0.0.1 -U zaporteiro -d zaporteiro; do sleep 1; done'

export ADMIN_PASSWORD_HASH SECRETS_KEY
export DATABASE_URL='postgres://zaporteiro:change-me@zaporteiro-try-db:5432/zaporteiro'
docker run -d --name zaporteiro-try --network zaporteiro-try -p 127.0.0.1:8080:8080 \
  -e DATABASE_URL -e ADMIN_PASSWORD_HASH -e SECRETS_KEY zaporteiro
```

`curl http://localhost:8080/healthz` answers `ok`, and the admin page is at
`http://localhost:8080`. If the router does not start, `docker logs zaporteiro-try` has the reason.
If WuzAPI runs in a container, put it on the trial's network, and the router reaches it by its
container name. Here `wuzapi` stands for the name of your WuzAPI container:

```sh
docker network connect zaporteiro-try wuzapi
```

To remove the trial, database included. Run the `disconnect` line only if you connected a WuzAPI
container:

```sh
docker rm -f -v echo-bot zaporteiro-try zaporteiro-try-db
docker network disconnect zaporteiro-try wuzapi
docker network rm zaporteiro-try
```

### Starting it from a checkout

The router builds and runs on Linux only.

With Rust and the development database (see [Development](#development)):

```sh
cp .env.example .env
chmod 600 .env
printf "ADMIN_PASSWORD_HASH='%s'\nSECRETS_KEY=%s\n" "$ADMIN_PASSWORD_HASH" "$SECRETS_KEY" >> .env
```

The added lines win over the ones above them. The placeholder hash of `.env.example` is refused at
startup on purpose. In `.env`, set the database password in the three places where `change-me`
stands. Then:

```sh
make up
set -a; . ./.env; set +a
cargo run --release
```

### Configuration

The router reads environment variables only. An empty value counts as unset.

| Variable | Required | Default | What it is |
|---|---|---|---|
| `DATABASE_URL` | yes | | A Postgres URL. The connection is not encrypted: `sslmode=require` fails. |
| `ADMIN_PASSWORD_HASH` | yes | | The argon2 hash of the admin password. |
| `SECRETS_KEY` | yes | | 32 bytes in standard base64. |
| `LISTEN_ADDR` | no | `0.0.0.0:8080` | IP address and port to listen on. |
| `PUBLIC_BASE_URL` | no | | Checked to be an absolute URL. Nothing uses it yet. |
| `DELIVERY_LOG_RETENTION_DAYS` | no | `7` | Days to keep the delivery log and the unmatched chats, at least 1. |
| `RUST_LOG` | no | `info` | Log filter. Logs are JSON lines on standard output. |

The router creates its tables at startup, so the database user needs the right to create them. It
does not wait for Postgres: if the database is not reachable, it exits.

### The stack file for a Raspberry Pi

[`deploy/compose.pi.yaml`](deploy/compose.pi.yaml) expects:

- A `.env` file beside it (`deploy/.env`) with `DATABASE_URL`, `ADMIN_PASSWORD_HASH` in single
  quotes and `SECRETS_KEY`. It sets `LISTEN_ADDR` itself. This writes the two secrets into a new
  file readable only by you. Add `DATABASE_URL` with an editor:

  ```sh
  (umask 077; printf "ADMIN_PASSWORD_HASH='%s'\nSECRETS_KEY=%s\n" \
    "$ADMIN_PASSWORD_HASH" "$SECRETS_KEY" >> deploy/.env)
  ```
- An existing Docker network named `postgres`, on which the database of `DATABASE_URL` answers.
- WuzAPI and the bots on the network `zaporteiro`, which the file creates. They reach the router at
  `http://zaporteiro:8080`.
- [caddy-docker-proxy](https://github.com/lucaslorentz/caddy-docker-proxy) on the host network, to
  serve the admin page at `http://zaporteiro.lan`. The router's port is also published on
  `127.0.0.1:8099`.

The proxy answers 404 for `/webhooks/*` and `/v1/*`. A bot outside the Docker network needs that
rule changed.

Then start it:

```sh
docker compose -f deploy/compose.pi.yaml up -d
```

`ZAPORTEIRO_TAG` in `deploy/.env` picks another tag than `latest`.

Give the admin page a host name of its own. Browsers send a cookie to every port of the same host,
so another service on that host name would receive the session cookie. The stack file serves the
page over plain HTTP, so the password crosses the LAN unencrypted.

On `docker stop`, the router refuses new webhooks at once, waits up to 20 s for the requests in
flight and then stops all the same. The whole stop takes at most 25 s, and the stack file gives it
30 s. Events still queued for delivery are lost. A media command still running after 20 s is cut
off, though its message may have been sent. WuzAPI, set up as below, makes its last try 35 s after
the first, so a router that stays away longer loses those events for good.

### Size and memory

- Image: 22.4 MB on amd64, 20.7 MB on arm64.
- Memory, measured on amd64: about 2 MiB idle, about 20 MiB during a login, and up to 710 MiB at the
  peak of a test with large bodies, full queues, two bots that never answer and two downloads of 48
  MiB at once. Each further such bot can hold 32 MiB more. The stack file sets `mem_limit: 896m`.
  Downloads are limited to two at once. Other answers from WuzAPI, such as a long contact list, are
  not limited in number. Each stays in memory until the bot has read it or the router has closed the
  connection, which it does when the bot takes nothing for 60 s.

### Size limits

| What | Limit | When it is passed |
|---|---|---|
| Webhook bodies held at once | 32 MiB | Other webhooks wait for their turn. |
| Command and raw request bodies held at once | 64 MiB | Other requests wait for their turn. |
| One body larger than its limit above | | 413 |
| One download request body, or one that opens a direct session | 64 KiB | 413 |
| A body still arriving after 30 s | | 408 |
| One answer from WuzAPI | 65 MiB | 502 `COMMAND_ERROR_CODE_PROVIDER_ERROR` |
| Media downloads at once | 2 | Other downloads wait for their turn. |
| Media in one download | 48 MiB | 422 `COMMAND_ERROR_CODE_INVALID`, and WuzAPI is not called. |
| A download answer the bot stops reading | 30 s | The connection breaks before the answer is whole. |
| Any answer the bot stops reading | 60 s | The connection is closed. |
| Events waiting for one bot | 256 events or 32 MiB of raw bodies | The oldest are dropped. |
| Delivery log rows and unmatched counts waiting for the database | 4096 | New ones are discarded. |

WuzAPI carries media as base64 inside JSON, so media above about 48 MiB can be neither sent nor
downloaded.

The download limits apply to `downloadMedia` and the five raw `/chat/download*` operations. A
download that waits for its turn keeps the bot's request open, with no time limit of the router's
own, and leaves the queue if the bot gives up. While it waits, it takes none of the 64 MiB that
command and raw request bodies share. The router checks the token, the grant and the raw permission
when its turn comes.

The router reads the media size from `mediaRef`, or from `FileLength` in a raw body. Whoever sent
the message wrote that number. The limit keeps large files away from WuzAPI, but a sender who
declares a small size for a large file gets past it: WuzAPI takes the whole file into memory, and
the router then refuses an answer over 65 MiB with 502.

A bot has to keep reading its download answer. After 30 s in which it takes none of it, the router
frees the answer's memory and its turn. A bot that reads 100 KiB a second or more keeps the answer.
One that reads much more slowly can count as not reading, because the router sees progress only when
the system's send buffer has drained far enough. A bot that reads again later gets fewer bytes than
`content-length` says, and then the connection closes. A bot that takes nothing for 60 s finds the
connection closed already, as with any other answer.

A bot that reads slowly but steadily keeps its turn for as long as it reads, so two such bots hold up
every other bot's downloads.

### When Postgres stops answering

Events are still delivered and commands still sent. They use the configuration the router already
holds, not the database.

The delivery log and the unmatched chats are written apart from the deliveries. Up to 4096 rows wait
for the database. Past that, new rows are discarded, and at most once a minute the router's log says
how many so far. Rows discarded after the last of those messages are not reported. A row that fails
to be written is not tried again.

A database call gives up after 10 s, so admin pages show an error instead of waiting. At startup the
router waits up to 60 s for its tables to be created, and the same wait covers a second router that
is creating them. Once the database answers again, everything works without a restart.

## First steps in the admin page

Log in with the admin password. A session lasts 12 hours, and a restart of the router ends all of
them.

A change applies at once. If the router saves it and then cannot apply it, for example because the
database went away in between, it tries again every 5 s until that works. Meanwhile **Activity** says
that a change may not be applied yet. If the database does not answer a change, the router cannot
tell whether it was saved. The page says so, and the router reloads what the database holds as soon
as it answers again.

### 1. The account

On **Accounts**, under **New account**, fill in:

- **Id**, for example `personal`: lowercase letters, digits and hyphens.
- **Gateway**, the program that is linked to WhatsApp: `WuzAPI`, or `GOWA`
  ([go-whatsapp-web-multidevice](https://github.com/aldinokemal/go-whatsapp-web-multidevice)). The
  router is written for GOWA 10.7.0. Its login, errors and device creation were checked against a
  real GOWA, but no WhatsApp message has gone through one yet. [With GOWA](#with-gowa) has its setup.
- **Base URL**, as the router reaches the gateway, for example `http://wuzapi:8080`.
- **Token**, the token of the WuzAPI user. For GOWA, its user name and password as `user:password`.
- **Webhook secret**, the key WuzAPI signs webhooks with. It needs at least 32 characters for
  WuzAPI to accept it; `openssl rand -hex 32` makes one.

Then **Create account**. The account's **Status** line says whether the router reaches WuzAPI.

### 2. The webhook in WuzAPI

Run WuzAPI with `WEBHOOK_FORMAT=json`, because the router does not read the default form format.
Run it with `-skipmedia` too: bots download media through the router, and media attached to
webhooks only makes them larger. Give WuzAPI a fixed `WUZAPI_GLOBAL_ENCRYPTION_KEY` of 32
characters (`openssl rand -hex 16` makes one). Without it, WuzAPI loses the webhook secret at every
restart and the router refuses its webhooks with 401.

Set `WEBHOOK_RETRY_COUNT=4` and `WEBHOOK_RETRY_DELAY_SECONDS=5` too. WuzAPI sends an event again
when the answer is not 2xx or does not arrive, and keeps the event in memory while it waits. The
delay doubles after every try. With the defaults, 5 tries and 30 s, one event stays for 7.5 minutes,
and a WuzAPI limited to 256 MiB has been killed this way while its receiver was down. With 4 tries
and 5 s it stays for 35 s, which is enough for a restart of the router.

Give WuzAPI the same secret and the address of the account's webhook. Set `WUZAPI_URL` to where
your shell reaches WuzAPI, and `WEBHOOK_URL` to where WuzAPI reaches the router
(`http://zaporteiro:8080/webhooks/personal` with the stack file,
`http://zaporteiro-try:8080/webhooks/personal` in the trial above, if WuzAPI is on that network).

```sh
WUZAPI_URL=http://localhost:8081
WEBHOOK_URL=http://zaporteiro:8080/webhooks/personal
printf 'WuzAPI user token: '; stty -echo; IFS= read -r WUZAPI_TOKEN; stty echo; echo; \
  printf 'Webhook secret: '; stty -echo; IFS= read -r WEBHOOK_SECRET; stty echo; echo
```

The commands hand the secrets to `curl` through `<(...)`, so they do not show in the process list:

```sh
curl -sS "$WUZAPI_URL/session/hmac/config" -H @<(printf 'token: %s\n' "$WUZAPI_TOKEN") \
  -H 'Content-Type: application/json' -d @<(printf '{"hmac_key":"%s"}' "$WEBHOOK_SECRET")
curl -sS "$WUZAPI_URL/webhook" -H @<(printf 'token: %s\n' "$WUZAPI_TOKEN") \
  -H 'Content-Type: application/json' -d "{\"webhookurl\":\"$WEBHOOK_URL\",\"events\":[\"All\"]}"
```

The router answers a webhook with 401 for a missing or wrong signature, 400 for an event it cannot
read and 404 for an unknown or disabled account. WuzAPI logs the status and sends the event again.

#### With GOWA

One GOWA can hold several WhatsApp accounts, which it calls devices. Give the device the same id as
the account in the router: the router refuses an event from any other device.

Run GOWA with these settings:

```sh
APP_BASIC_AUTH=gowa:<password>        # the account's Token in the router
APP_STATICS_REQUIRE_AUTH=true         # sent media needs the password too
WHATSAPP_WEBHOOK=http://zaporteiro:8080/webhooks/personal
WHATSAPP_WEBHOOK_SECRET=<secret>      # the account's Webhook secret in the router
WHATSAPP_WEBHOOK_INCLUDE_RAW=true
WHATSAPP_AUTO_DOWNLOAD_MEDIA=false
WHATSAPP_WEBHOOK_MAX_ATTEMPTS=7
```

- The router refuses a message that comes without the raw event.
- Leave `WHATSAPP_WEBHOOK_EVENTS` unset. The list in GOWA's own example file has no `device.*`
  events, so the router would not hear that the account connected or disconnected.
- Leave `WHATSAPP_WEBHOOK_INCLUDE_OUTGOING` off, or bots receive the messages they send.
- With 7 attempts GOWA waits at least 31 s in total, which is enough for a restart of the router.
- The clocks of the two machines have to agree. The router refuses a webhook signed more than 5
  minutes ago.

Then create the device and ask for a pairing code. `GOWA_URL` is where your shell reaches GOWA, and
the phone number has the country code and only digits:

```sh
GOWA_URL=http://localhost:3000
printf 'GOWA password: '; stty -echo; IFS= read -r GOWA_PASSWORD; stty echo; echo
gowa() { curl -sS -K <(printf 'user = "gowa:%s"\n' "$GOWA_PASSWORD") \
  -H 'Content-Type: application/json' "$@"; echo; }
gowa "$GOWA_URL/devices" -d '{"device_id":"personal"}'
gowa "$GOWA_URL/devices/personal/login/code" -d '{"phone":"15550100000"}'
```

On the phone, open **Linked devices**, choose to link with a phone number and type the `pair_code`.

### 3. A bot

On **Bots**, under **New bot**:

- **Id**, for example `echo-bot`, and a **Name**.
- **Delivery URL**, where the router posts events, for example `http://echo-bot:9000/events`. Leave
  it empty if the bot only sends.
- **Format**: `Canonical events`, `Raw WuzAPI events` or `Canonical and raw WuzAPI events`. GOWA has
  the same two raw formats under its own name.

**Create bot** shows the **Token** and the **Signing secret** once. Copy both now. The token is what
the bot sends commands with, and the signing secret is what it checks deliveries with. Both can be
rotated on the bot's page.

### 4. A route

On **Routes**, under the account, **Add a route**:

- **Which chats**: `One chat`, `All groups`, `All direct chats` or `Account events`.
- **Events** to deliver, for chats. Only messages are checked at first.
- **Which account events**, for `Account events`. Connected, disconnected and logged out are checked
  at first; pairing required and history sync are not (see [Formats](#formats)).
- **Allowed senders** and **Blocked senders**, and a condition on the **Text**, if you want them.
- **Include messages this account sends**, off at first.
- **Send to these bots**.

Then **Create route**. Of the events without a chat, only account events can be routed, with
`Account events`: connected, disconnected, logged out, pairing required and history sync.

### 5. A grant

On **Grants**, under the account, press **Edit** on the bot. Under **Add a grant**, choose the chats
and press **Add grant**. What a grant opens:

- The bot can send only to the granted chats, and to the private chats it has open during a game.
- In a granted group, it can also read the group's details and add, remove, promote or demote
  members.
- With at least one grant on an account, the standard commands also let it look up any person, get
  the picture of any person or group and download media there, even outside the granted chats.
- It calls only the raw operations checked for it under **Raw operations**, saved with **Save raw
  operations**.

A bot that runs a game in a group may need the players' private chats while it runs. For that,
choose the group under **Private chats during a game**, set the longest session in minutes and press **Save
group**. The open sessions are listed there, each with an **End now** button. The bot's side is in
[Private chats for a limited time](#private-chats-for-a-limited-time).

**Activity** shows each bot's queue, the last deliveries and the chats whose events no bot received.
The router removes a delivery from the log after `DELIVERY_LOG_RETENTION_DAYS`, and a chat once it
has had no such event for as long. Deleting an account removes its chats from that list.

## Receiving deliveries

The router sends each event to the bot's delivery URL as a `POST` with a JSON body and these
headers:

| Header | Value |
|---|---|
| `content-type` | `application/json` |
| `x-delivery-id` | 32 hex characters, the same in every retry of a delivery |
| `x-signature-sha256` | HMAC-SHA256 of the body, in hex, keyed with the signing secret |

### Formats

The bot's format decides what the body holds:

| Format | `event` (the router's own fields) | `raw` (what the gateway sent) |
|---|---|---|
| Canonical events | yes | no |
| Raw WuzAPI events, Raw GOWA events | no | yes |
| Canonical and raw WuzAPI events, Canonical and raw GOWA events | yes | yes |

A canonical delivery looks like this:

```json
{
  "deliveryId": "3f1c9a0d5b7e4c2a8d6f0b1e2c3a4d5f",
  "schemaVersion": 1,
  "accountId": "personal",
  "provider": "wuzapi",
  "receivedAt": "2026-01-15T12:00:01.250+00:00",
  "event": {
    "chat": {"id": "120363000000000000@g.us", "kind": "CHAT_KIND_GROUP"},
    "sender": {"id": "5500000000000@s.whatsapp.net", "pushName": "Example"},
    "messageId": "3EB0000000000000000000",
    "timestamp": "2026-01-15T12:00:00+00:00",
    "message": {"text": "ping"}
  }
}
```

Fields with their default value (`false`, `""`, an empty list) are left out, so a message from
somebody else has no `fromMe`.

`raw` is the whole body of the gateway's webhook, byte for byte. From WuzAPI it is
`{"type": "Message", "event": {...}, ...}`. A bot with a raw format gets nothing from an account on
the other gateway.

In a raw format, two account events carry much more than their kind. Pairing required carries the
QR code that links a device to the account. History sync carries past messages from every chat of
the account, with the names and ids of its contacts, whatever the routes say. Send these two in a
raw format only to bots you trust with the whole account. The canonical format carries only the
kind.

### Checking the signature

The key is the signing secret as the admin page shows it, used as text: do not decode it. Compute
the signature over the body bytes as received, before parsing them. In Go, as `signature.go`:

```go
package main

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
)

// signed reports whether signature, the value of x-signature-sha256, matches body.
func signed(secret string, body []byte, signature string) bool {
	received, err := hex.DecodeString(signature)
	if err != nil {
		return false
	}
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write(body)
	return hmac.Equal(received, mac.Sum(nil))
}
```

### Retries

A bot has 5 s to answer each attempt.

| Answer | What the router does |
|---|---|
| 2xx | The delivery is done. |
| 5xx, no answer in 5 s, or a connection or network error | Tries again after 1 s, 5 s and 20 s: four attempts in all. |
| Anything else, redirects and 429 included | Gives up at once. |

So answer first and do the slow work afterwards. The router never resends a delivery you answered
with 2xx. A bot that cannot lose one must save it before answering.

A delivery that **Activity** marks as failed may still have arrived, up to four times. A bot must
ignore a delivery id it has already handled. `deliveryId` in the body is the same id as
`x-delivery-id`, and the signature covers it. It does not cover the header. The id belongs to one
delivery to one bot: it is not the WhatsApp message id, and it says nothing about the same webhook
arriving twice from WuzAPI.

### Order and queues

Each bot with a delivery URL has its own queue and receives one delivery at a time, in the order the
router got them. A slow bot delays only itself. Its queue holds 256 events or 32 MiB of raw bodies,
whichever comes first; past that the oldest events are dropped.

Changes in the admin page also reach the events that are waiting. Before each attempt, the router
checks the event against the accounts and routes as they are then, and reads the bot's URL, signing
secret and format. A retry after you rotate the signing secret is signed with the new one and keeps
its delivery id.

An event that no longer goes to the bot is removed and not delivered. That happens when its route is
deleted, disabled or changed so that it no longer matches, when the direct session that brought it
ends, when its account is disabled or deleted, and when the bot's new format does not accept the
provider. **Activity** counts these as removed. One that had already been tried is also listed there
as failed, with the error `removed`. An attempt in progress is not interrupted. The router checks an
event only when its turn comes, so if you restore the route before then, the event is delivered. A
waiting event is also removed when the router learns that a number has another LID, or that the
event's sender is blocked.

Events are lost, without a later redelivery, when the router stops, and when a bot is disabled,
deleted or left without a delivery URL.

### Event fields

`event` has these common fields:

| Field | Content |
|---|---|
| `chat` | `id` and `kind` (`CHAT_KIND_GROUP`, `CHAT_KIND_DIRECT`, `CHAT_KIND_OTHER`). Absent in events without a chat. |
| `sender` | `id`, `lid` and `pushName`. Absent when the gateway names nobody. |
| `messageId` | WhatsApp's message id. |
| `timestamp` | The time of the event, or the time the router received it if the event has none. |
| `fromMe` | `true` for what the account itself sent. |

and one of these:

| Field | Content |
|---|---|
| `message` | `text` (or the media caption), `quotedMessageId`, `quotedMedia`, `mentions`, `media` |
| `messageEdit` | `targetMessageId`, `text` |
| `messageDelete` | `targetMessageId` |
| `reaction` | `targetMessageId`, `emoji` (absent when the reaction was removed) |
| `pollVote` | `pollMessageId`, `options`, `optionHashes` |
| `groupChange` | `subject`, `description`, `added`, `removed`, `promoted`, `demoted` |
| `presence` | `state`: `PRESENCE_STATE_COMPOSING` (typing), `PRESENCE_STATE_RECORDING` (recording audio) or `PRESENCE_STATE_PAUSED` |
| `receipt` | `kind` (`RECEIPT_KIND_DELIVERED`, `RECEIPT_KIND_READ`, `RECEIPT_KIND_PLAYED`), `messageIds` |
| `accountEvent` | `kind`: `ACCOUNT_EVENT_KIND_CONNECTED`, `..._DISCONNECTED`, `..._LOGGED_OUT`, `..._PAIRING_REQUIRED`, `..._HISTORY_SYNC` |
| `other` | `type`, the type of the gateway's event |

`media` has `kind` (`MEDIA_KIND_IMAGE`, `_VIDEO`, `_AUDIO`, `_VOICE_NOTE`, `_DOCUMENT`,
`_STICKER`), `mimeType`, `caption`, `fileName`, `size` (a string, as protobuf writes 64-bit numbers)
and `mediaRef`, which `downloadMedia` takes. `quotedMedia` is the same for the message that a reply
quotes, so a bot can work on a picture that somebody replies to.

A `pollVote` holds everything the person has chosen in that poll at that moment, and neither list
when they took their vote back. `optionHashes` are the SHA-256 of the option texts, in base64.
`options` has the texts themselves, but only for polls sent through WuzAPI since it last started, so
compare the hashes if you need every vote. A vote that WuzAPI cannot decrypt arrives as `other`.

Typing notices arrive only while WuzAPI's session is online, which is its default
(`-autopresence available`).

### Chat and sender ids

A person has two ids in WhatsApp: a phone number (`5500000000000@s.whatsapp.net`) and a LID
(`100000000000000@lid`). `chat.id` and `sender.id` can be either. `sender.id` is the
phone number when the gateway gives it, and then `sender.lid` has the LID if it is known too. When
only the LID is known it is in `sender.id`, so do not assume that `sender.id` is a phone number.
Routes and grants treat both ids as the same person once the router has learned the pair, from an
event or by asking WuzAPI. Until then, a blocked phone number does not stop messages that arrive
under the LID, and the log says `a blocked number has no known LID`.

## Sending commands

A bot sends a command as JSON to `POST /v1/accounts/{account}/commands`, with its token as
`Authorization: Bearer`. The body holds one command, named by its key:

```sh
printf 'Bot token: '; stty -echo; IFS= read -r BOT_TOKEN; stty echo; echo
```

```sh
curl -sS http://localhost:8080/v1/accounts/personal/commands \
  -H @<(printf 'Authorization: Bearer %s\n' "$BOT_TOKEN") \
  -d '{"sendText": {"chat": {"id": "120363000000000000@g.us"}, "text": "hello"}}'
```

The answer has the same key, with the message id and time. With GOWA there is no time:

```json
{"sendText":{"messageId":"3EB0000000000000000000","timestamp":"2026-01-15T12:00:00+00:00"}}
```

A body may also have `accountId`, which must then match the path. An unknown field is refused.

The router checks the token, the account, the grant and the raw permission again after the body has
arrived. A bot that lost any of them in the admin page during an upload is refused, and WuzAPI never
gets the call.

### Commands

Ids must be complete (`...@g.us`, `...@s.whatsapp.net`, `...@lid`), not bare phone numbers.

| Command | Fields | Answer | Grant needed |
|---|---|---|---|
| `sendText` | `chat`, `text`, `quotedMessageId`, `quotedSenderId`, `mentions` | `messageId`, `timestamp` | on the chat |
| `sendMedia` | `chat`, `kind`, `mimeType`, `data` (base64), `caption`, `fileName`, `quotedMessageId`, `quotedSenderId`, `mentions`, `gif` | `messageId`, `timestamp` | on the chat |
| `sendPoll` | `chat`, `question`, `options`, `maxAnswers` (0 is any number) | `messageId` | on the chat |
| `editMessage` | `chat`, `targetMessageId`, `text`, `mentions` | nothing | on the chat |
| `deleteMessage` | `chat`, `targetMessageId`, `targetSenderId`, `targetFromMe` | nothing | on the chat |
| `pinMessage` | `chat`, `targetMessageId`, `targetSenderId`, `targetFromMe`, `seconds` (0 unpins) | nothing | on the chat |
| `sendReaction` | `chat`, `targetMessageId`, `targetSenderId`, `targetFromMe`, `emoji` (empty removes) | nothing | on the chat |
| `setPresence` | `chat`, `state` | nothing | on the chat |
| `getGroupInfo` | `chat` | `chat`, `subject`, `description`, `participants`, `adminIds`, `superAdminIds`, `locked` | on the group |
| `updateParticipants` | `chat`, `action`, `participantIds` | `participants` | on the group |
| `listGroups` | none | `groups`, the granted ones only | any on the account |
| `getUserInfo` | `chat` (a person) | `sender`, `status` | any on the account |
| `getAvatar` | `chat` | `url` | any on the account |
| `downloadMedia` | `mediaRef` from an event | `mimeType`, `data` | any on the account |

- `kind` is one of the `MEDIA_KIND_` values above. The MIME type must fit it. A document needs
  `fileName` and only a document has one. Only images, videos and documents have a `caption`
  and `mentions`.
- The `participants` of a group have `id` and `lid` as in a [sender](#chat-and-sender-ids).
  `adminIds` includes the super admins. `locked` is true when only admins can change the settings
  of the group and pin messages. With GOWA, `listGroups` has no `description` and no `locked`.
- `gif` is for a video that plays by itself, in a loop and without sound. WuzAPI cannot send one, and
  GOWA can.
- A quote needs both `quotedMessageId` and `quotedSenderId`.
- A reaction, a deletion or a pin in a group needs `targetSenderId`, unless `targetFromMe` is `true`.
- A poll needs at least two different `options`.
- To tag a person, `text` or `caption` needs `@` and the digits of the same id you put in `mentions`.
  GOWA turns a LID it knows into the phone number in the tag, but leaves the text alone. With it, use
  the phone number in both places whenever you know it, or people see the digits instead of a name.
- With GOWA an edited text keeps no `mentions`.
- With GOWA, `getAvatar` answers with no `url` for a chat without a picture. A hidden picture is an
  error.
- WhatsApp only lets the account edit its own messages. It can delete other people's messages in a
  group where it is an admin, and nobody else's in a private chat.
- `seconds` is 86400, 604800 or 2592000 (1, 7 or 30 days), or 0 to unpin.
- `state` is `PRESENCE_STATE_COMPOSING`, `PRESENCE_STATE_RECORDING` or `PRESENCE_STATE_PAUSED`.
  GOWA cannot show that the account is recording.
- `action` is `PARTICIPANT_ACTION_ADD`, `_REMOVE`, `_PROMOTE` or `_DEMOTE`.
- `updateParticipants` answers with the `id` of each person and whether WhatsApp `refused` the
  change. The `id` can be the LID of a person you named by phone. WuzAPI does not say who was refused,
  so with it the list is empty. GOWA changes people by phone number, so a LID whose phone it does not
  know is a 422 and nobody is changed.

### Errors

A refused command or raw call answers with a status and `{"code": "...", "message": "..."}`:

| Status | `code` | Meaning |
|---|---|---|
| 401 | `COMMAND_ERROR_CODE_UNAUTHENTICATED` | No token, an unknown token, or a disabled bot. |
| 403 | `COMMAND_ERROR_CODE_NOT_GRANTED` | No grant for this, a raw operation that is not checked, or a group without a direct permission. |
| 404 | `COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT` | No such account, or it is disabled. |
| 400 | `COMMAND_ERROR_CODE_INVALID` | The body could not be read. |
| 408 | `COMMAND_ERROR_CODE_INVALID` | The body was still arriving after 30 s. |
| 413 | `COMMAND_ERROR_CODE_INVALID` | The body is over 64 MiB, or over 64 KiB for a download or a direct session. |
| 422 | `COMMAND_ERROR_CODE_INVALID` | The command is not valid. `message` says why. |
| 422 | `COMMAND_ERROR_CODE_UNSUPPORTED_BY_PROVIDER` | The gateway lacks the capability: `gif` in WuzAPI, the recording state in GOWA. |
| 502 | `COMMAND_ERROR_CODE_PROVIDER_REFUSED` | The gateway answered 400, 404, 422 or 500: it could not do this, usually because WhatsApp refused. The same call again gets the same answer. |
| 502 | `COMMAND_ERROR_CODE_PROVIDER_ERROR` | The gateway is down or not connected to WhatsApp, timed out, or answered more than 65 MiB. |
| 503 | `COMMAND_ERROR_CODE_UNAVAILABLE` | The database failed while a direct session changed. Call again. |

The router waits 10 s for WuzAPI. It waits 30 s for `listGroups`, `sendMedia`, `downloadMedia` and
the raw operations that do the same, because WuzAPI's first group list after a start can take longer
than 10 s on an account with many groups. With GOWA it also waits 30 s for `sendText`, because GOWA
looks up the people named in the text before it sends. A download's wait for its turn is not part
of those 30 s, so give the bot's HTTP client a generous timeout. After a
`COMMAND_ERROR_CODE_PROVIDER_ERROR` the message may have been sent all the same, so do not resend
blindly.

### Raw operations

For what the commands do not cover, `/v1/accounts/{account}/raw/{path}` passes a call to WuzAPI's
own API (an account on GOWA has no raw operations), with the same bot token. The bot needs the operation checked under **Raw operations**. The
query string and body go to WuzAPI, and its status and body come back, errors included. The router
adds the account's WuzAPI token.

```sh
curl -sS http://localhost:8080/v1/accounts/personal/raw/group/list \
  -H @<(printf 'Authorization: Bearer %s\n' "$BOT_TOKEN")
```

Where the table names a field, the router reads the chat from it and requires a grant on that chat.
The field must appear exactly once, spelled as here, with a complete id.

| Operation | Chat named in | Also needs |
|---|---|---|
| `POST /chat/send/raw` | body `Phone` | grant on the chat |
| `POST /chat/send/text` | body `Phone` | grant on the chat |
| `POST /chat/send/image` | body `Phone` | grant on the chat |
| `POST /chat/send/audio` | body `Phone` | grant on the chat |
| `POST /chat/send/video` | body `Phone` | grant on the chat |
| `POST /chat/send/document` | body `Phone` | grant on the chat |
| `POST /chat/send/sticker` | body `Phone` | grant on the chat |
| `POST /chat/send/contact` | body `Phone` | grant on the chat |
| `POST /chat/send/edit` | body `Phone` | grant on the chat |
| `POST /chat/react` | body `Phone` | grant on the chat |
| `POST /chat/presence` | body `Phone` | grant on the chat |
| `POST /chat/delete` | body `Phone` | grant on the chat |
| `POST /chat/send/poll` | body `group` | grant on the chat |
| `POST /chat/pin` | body `Chat` | grant on the chat |
| `POST /group/updateparticipants` | body `GroupJID` | grant on the group |
| `GET /group/info` | query `groupJID` | grant on the group |
| `GET /group/list` | | nothing; the answer holds granted groups only |
| `POST /user/info` | | nothing |
| `POST /user/avatar` | | nothing |
| `POST /chat/downloadimage` | | nothing |
| `POST /chat/downloadvideo` | | nothing |
| `POST /chat/downloadaudio` | | nothing |
| `POST /chat/downloaddocument` | | nothing |
| `POST /chat/downloadsticker` | | nothing |
| `GET /session/status` | | nothing; the answer holds `connected`, `loggedIn`, `jid` and `name` only |
| `GET /user/lid/{jid}` | | nothing; `{jid}` must be a complete id |
| `GET /user/contacts` | | nothing; it returns the account's whole address book |

The router accepts `GET`, `POST`, `PUT` and `DELETE` on this path. No operation in the table uses
`PUT` or `DELETE`, so those answer 403.

### Private chats for a limited time

A bot that runs a game in a group may need the players' private chats, but only while the game
runs. For that it opens a direct session. You first allow it for the group on the bot's grant page,
under **Private chats during a game**, with a time limit in minutes. The bot then names the players:

```sh
curl -sS -X PUT http://localhost:8080/v1/accounts/personal/direct-sessions/game-1 \
  -H @<(printf 'Authorization: Bearer %s\n' "$BOT_TOKEN") \
  -d '{"groupId": "120363000000000000@g.us", "participantIds": ["5500000000000@s.whatsapp.net"], "seconds": 3600}'
```

```json
{"expiresAt":"2026-01-15T13:00:00+00:00"}
```

Until then, what those people write to the account in private reaches the bot, and so do their poll
votes. The bot can send to them with commands and raw operations. No route or grant for the private
chats is needed. Edits, reactions, deletions and what the account's owner writes to a player do not
reach the bot. If the owner plays too, their chat with themself counts as their private chat.

- The bot chooses the session's name: 1 to 64 letters, digits, `_` or `-`. It can have 32 sessions
  open per account, each with up to 256 people.
- Everyone named must be in the group at that moment, or the router refuses the whole call with 422.
  Someone who leaves the group later stays in the session until it ends.
- Without `seconds`, the session lasts as long as the limit allows. A longer wish is cut to the
  limit, so read `expiresAt`.
- The same call with the same name replaces the players and the end. The limit still counts from the
  first call, and the group must be the same. A bot that restarted can repeat its call.
- `DELETE` on the same path ends the session and answers 204, also when there was none.

The end takes effect at once: the router drops a message that is still waiting for delivery. Open
sessions are in the database, so a restart of the router keeps them. You can also end a session or
remove the group in the admin page, so a bot can get a 403 in the middle of a game.

## Go bots

The module [`sdk-go`](sdk-go) has the message types of the contract, generated from
[`proto/zaporteiro/v1`](proto/zaporteiro/v1):

```sh
go get github.com/ItzTas/zaporteiro/sdk-go/routerpb
```

Decode with `protojson` and `DiscardUnknown: true`. It keeps a bot working when the router adds a
field, and it is required for deliveries with `raw`, which is not part of the protobuf message. Read
`raw` with `encoding/json`. Timestamps end in `+00:00`, which `protojson` accepts.

This `main.go`, with [`signature.go`](#checking-the-signature) beside it, is a bot that answers
`ping` with `pong`. It needs `SIGNING_SECRET`, `BOT_TOKEN` and `ROUTER_URL` (for example
`http://zaporteiro:8080`), listens on port 9000, and takes deliveries on `/events` in a format with
`event`.

```go
package main

import (
	"bytes"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"sync"
	"time"

	"github.com/ItzTas/zaporteiro/sdk-go/routerpb"
	"google.golang.org/protobuf/encoding/protojson"
)

var (
	decode = protojson.UnmarshalOptions{DiscardUnknown: true}
	client = &http.Client{Timeout: time.Minute}
	// A real bot also forgets old ids.
	handled sync.Map
)

func main() {
	// An empty signing secret would be a key that anyone has.
	for _, name := range []string{"SIGNING_SECRET", "BOT_TOKEN", "ROUTER_URL"} {
		if os.Getenv(name) == "" {
			log.Fatalf("%s is not set", name)
		}
	}
	http.HandleFunc("POST /events", receive)
	log.Fatal(http.ListenAndServe(":9000", nil))
}

func receive(w http.ResponseWriter, r *http.Request) {
	body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 100<<20))
	if err != nil {
		w.WriteHeader(http.StatusInternalServerError)
		return
	}
	if !signed(os.Getenv("SIGNING_SECRET"), body, r.Header.Get("x-signature-sha256")) {
		w.WriteHeader(http.StatusUnauthorized)
		return
	}
	delivery := &routerpb.Delivery{}
	if err := decode.Unmarshal(body, delivery); err != nil {
		log.Print(err)
		w.WriteHeader(http.StatusBadRequest)
		return
	}
	if _, repeated := handled.LoadOrStore(delivery.GetDeliveryId(), true); repeated {
		return
	}
	// The router waits 5 s, so the work goes on after the answer.
	go handle(delivery)
}

func handle(delivery *routerpb.Delivery) {
	event := delivery.GetEvent()
	text := event.GetMessage().GetText()
	log.Printf("%s from %s: %q", delivery.GetDeliveryId(), event.GetSender().GetId(), text)
	if event.GetFromMe() || text != "ping" {
		return
	}
	pong := &routerpb.Command{Kind: &routerpb.Command_SendText{
		SendText: &routerpb.SendText{Chat: event.GetChat(), Text: "pong"},
	}}
	result, err := send(delivery.GetAccountId(), pong)
	if err != nil {
		log.Print(err)
		return
	}
	log.Printf("sent %s", result.GetSendText().GetMessageId())
}

func send(account string, command *routerpb.Command) (*routerpb.CommandResult, error) {
	body, err := protojson.Marshal(command)
	if err != nil {
		return nil, err
	}
	url := os.Getenv("ROUTER_URL") + "/v1/accounts/" + account + "/commands"
	request, err := http.NewRequest(http.MethodPost, url, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	request.Header.Set("Authorization", "Bearer "+os.Getenv("BOT_TOKEN"))
	response, err := client.Do(request)
	if err != nil {
		return nil, err
	}
	defer response.Body.Close()
	answer, err := io.ReadAll(response.Body)
	if err != nil {
		return nil, err
	}
	if response.StatusCode != http.StatusOK {
		refusal := &routerpb.CommandError{}
		if err := decode.Unmarshal(answer, refusal); err != nil {
			return nil, fmt.Errorf("status %d: %w", response.StatusCode, err)
		}
		return nil, fmt.Errorf("%s: %s", refusal.GetCode(), refusal.GetMessage())
	}
	result := &routerpb.CommandResult{}
	return result, decode.Unmarshal(answer, result)
}
```

To run it in the trial, put both files in a new folder and build it there:

```sh
go mod init echo-bot
go get github.com/ItzTas/zaporteiro/sdk-go/routerpb
CGO_ENABLED=0 GOOS=linux go build -o echo-bot .
```

Then start it with the bot's two secrets:

```sh
printf 'Signing secret: '; stty -echo; IFS= read -r SIGNING_SECRET; stty echo; echo; \
  printf 'Bot token: '; stty -echo; IFS= read -r BOT_TOKEN; stty echo; echo
```

```sh
export SIGNING_SECRET BOT_TOKEN
docker run -d --name echo-bot --network zaporteiro-try -e SIGNING_SECRET -e BOT_TOKEN \
  -e ROUTER_URL=http://zaporteiro-try:8080 -v "$PWD/echo-bot:/echo-bot:ro" alpine /echo-bot
```

With the stack file, use the network `zaporteiro` and `http://zaporteiro:8080`. Send `ping` from
another person's phone, in a chat that the route and the grant cover: the bot ignores what the
account itself sends. `docker logs echo-bot` shows what it received.

### whatsmeow bots and the raw format

The code below also needs `go get go.mau.fi/whatsmeow`.

WuzAPI writes its events with Go's `encoding/json`, so a
[whatsmeow](https://github.com/tulir/whatsmeow) bot cannot hand the whole `event` to either decoder:

1. Decode `event` with `encoding/json`, into `Info` (`types.MessageInfo`) and `Message`, left
   undecoded.
2. In `Message`, rename what `encoding/json` wrote for protobuf oneofs. An audio sticker has
   `"Audio": {"AudioMessage": ...}`, which `protojson` reads only as `"audioMessage": ...`.
3. Decode `Message` with `protojson` and `DiscardUnknown: true`.

Without step 2, the audio of an audio sticker is dropped. `encoding/json` alone fails on that
message, and strict `protojson` fails on stickers. This file does the three steps:

```go
package main

import (
	"bytes"
	"encoding/json"
	"strings"

	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/types"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/reflect/protoreflect"
)

// decodeWuzapiMessage reads the raw field of a delivery, when its type is "Message".
func decodeWuzapiMessage(raw []byte) (types.MessageInfo, *waE2E.Message, error) {
	var webhook struct {
		Event struct {
			Info    types.MessageInfo
			Message any
		} `json:"event"`
	}
	message := &waE2E.Message{}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	if err := decoder.Decode(&webhook); err != nil {
		return types.MessageInfo{}, nil, err
	}
	info := webhook.Event.Info
	if webhook.Event.Message == nil {
		return info, message, nil
	}
	tree := renameOneofs(webhook.Event.Message, message.ProtoReflect().Descriptor())
	renamed, err := json.Marshal(tree)
	if err != nil {
		return info, nil, err
	}
	err = protojson.UnmarshalOptions{DiscardUnknown: true}.Unmarshal(renamed, message)
	return info, message, err
}

// renameOneofs walks the JSON of a protobuf message and puts the member of each
// oneof under the name protojson reads.
func renameOneofs(node any, message protoreflect.MessageDescriptor) any {
	object, ok := node.(map[string]any)
	if !ok {
		return node
	}
	renamed := make(map[string]any, len(object))
	for key, value := range object {
		field := message.Fields().ByName(protoreflect.Name(key))
		if field == nil {
			field = message.Fields().ByJSONName(key)
		}
		if field != nil {
			renamed[key] = renameIn(value, field)
			continue
		}
		oneof := oneofNamed(message, key)
		if oneof == nil {
			renamed[key] = value
			continue
		}
		// An empty oneof is null and leaves nothing behind.
		members, _ := value.(map[string]any)
		for name, member := range members {
			for i := range oneof.Fields().Len() {
				field := oneof.Fields().Get(i)
				if sameName(name, field.Name()) {
					renamed[field.JSONName()] = renameIn(member, field)
				}
			}
		}
	}
	return renamed
}

func renameIn(value any, field protoreflect.FieldDescriptor) any {
	if field.Message() == nil || field.IsMap() {
		return value
	}
	list, ok := value.([]any)
	if !ok {
		return renameOneofs(value, field.Message())
	}
	for i, item := range list {
		list[i] = renameOneofs(item, field.Message())
	}
	return list
}

func oneofNamed(message protoreflect.MessageDescriptor, key string) protoreflect.OneofDescriptor {
	for i := range message.Oneofs().Len() {
		if oneof := message.Oneofs().Get(i); sameName(key, oneof.Name()) {
			return oneof
		}
	}
	return nil
}

// sameName compares a Go field name with a protobuf name.
func sameName(goName string, name protoreflect.Name) bool {
	return strings.EqualFold(goName, strings.ReplaceAll(string(name), "_", ""))
}
```

The bot cannot decrypt a poll vote, because the keys are in WuzAPI. Read the `pollVote` that stands
beside `event` in `raw`: `pollCreationMsgID`, `selectedOptions` and `selectedHashesB64`.

To get `raw` out of a delivery:

```go
var delivery struct {
	Raw json.RawMessage `json:"raw"`
}
```

## Development

Prerequisites:

- Rust 1.99.1, which `rustup` installs from [`rust-toolchain.toml`](rust-toolchain.toml).
- Go 1.27.2, pinned in [`.prototools`](.prototools).
- `protoc` with its well-known types (`google/protobuf/*.proto`), for `make generate`. Nothing pins
  its version.
- Docker with Compose.

`make up` starts the development Postgres on `127.0.0.1:5432`, with the password in `.env`, and
returns once the database is healthy. The tests that need a database use `TEST_DATABASE_URL` and
are skipped without it:

```sh
cp -n .env.example .env
make up
export TEST_DATABASE_URL=postgres://zaporteiro:change-me@127.0.0.1:5432/zaporteiro?sslmode=disable
make check
```

`cp -n` keeps an existing `.env`. Use your own password in the URL if you changed it.

- `make check` runs the format check, Clippy and the tests.
- `make generate` writes `src/generated/` and `sdk-go/routerpb/` from `proto/`. Commit the result.
- `git config core.hooksPath .githooks` turns on the hooks: formatting and tests before a commit,
  and a check of the commit message (Conventional Commits).

After a change to the database schema, rebuild the development database. This deletes its data:

```sh
docker compose down -v && make up
```

Modules:

| Path | What is there |
|---|---|
| `src/app.rs`, `src/config.rs` | Startup, routes, configuration |
| `src/inbound.rs` | The webhook |
| `src/provider/` | What is specific to WuzAPI |
| `src/rules.rs` | Route and grant matching |
| `src/direct.rs` | Direct sessions |
| `src/identity/` | LID and phone number pairs |
| `src/delivery/` | Queues, retries, HTTP delivery |
| `src/outbound/` | Commands, raw operations and direct sessions |
| `src/admin/`, `templates/`, `static/` | The admin page |
| `src/store.rs`, `sql/schema/` | Database |
| `crates/codegen/` | Rust code from `proto/` |

`static/htmx.min.js` is `dist/htmx.min.js` of the npm package `htmx.org` 2.0.11, SHA-256
`d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717`.
