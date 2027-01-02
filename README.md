<p align="center">
  <img src="./assets/cenvy.png" width="96" height="96" alt="Cenvy logo" />
</p>

<h1 align="center">Cenvy</h1>

<p align="center">Automatically split and track recurring bills with PayNow directly from Telegram!</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#use-it">Use it</a> ·
  <a href="#commands">Commands</a> ·
  <a href="#settings">Settings</a> ·
  <a href="#your-data">Your data</a> ·
  <a href="#license">License</a>
</p>

Cenvy is a Telegram bot for the friend who pays for everyone's Spotify Family, Netflix or iCloud. It bills each person on the day you pick, gives them a PayNow QR with their amount already filled in, and reminds them until they pay, so you don't have to.

- **Bills itself.** Monthly, quarterly, half-yearly or yearly. Skip a bill, or send the next one sooner.
- **QR with the amount locked in.** Each person gets their own PayNow QR to scan or save.
- **Reminders that stop.** They go out after 3, 7 and 14 days, in the group and by DM, and only to people who still owe. Anyone can snooze theirs for two days.
- **Keeps the tab.** Paid early? It counts towards the next bill. Missed one? It adds up.
- **Works in a group or in DMs.** Share one link and friends can join.

Cenvy never touches your money. Friends pay you straight through their bank app, and you confirm each payment once it shows up in yours.

## Install

You run your own copy of Cenvy, on your computer or a server. You need:

- a bot token from [@BotFather](https://t.me/BotFather) (send it `/newbot`)
- [Rust](https://rustup.rs) 1.89 or newer, or Docker. On Linux, Rust also needs a C compiler (`sudo apt install build-essential`)

### 1. Get the app

```bash
cargo install --git https://github.com/wangwavy/cenvy --locked runtime
```

This installs the `cenvy` command.

### 2. Set it up

Make a new folder for Cenvy, open a terminal in it, and run:

```bash
cenvy setup
```

Paste the token from BotFather. Cenvy makes its keys and saves everything in a file called `.env`. Keep a copy of that file somewhere safe. Without it, Cenvy can't read the PayNow details it saved.

### 3. Start it

Run this in the same folder:

```bash
cenvy poll
```

Open your bot in Telegram and tap **Start**. Cenvy bills and reminds only while it is running. If it was off on a bill day, it catches up when you start it again. Closing the window or restarting the computer stops it. Docker, below, starts it again by itself.

### With Docker

```bash
git clone https://github.com/wangwavy/cenvy
cd cenvy
docker build -t cenvy .
docker run --rm -it -v cenvy-data:/var/lib/cenvy cenvy setup
docker run -d --name cenvy --restart unless-stopped -v cenvy-data:/var/lib/cenvy cenvy poll
```

Your `.env` and your data stay in the `cenvy-data` volume.

### With a webhook

`cenvy poll` works on a server too and needs no domain. If you have an HTTPS address, Telegram can send messages to it instead:

```bash
cenvy set-webhook https://your-domain.example/webhook
cenvy set-commands
cenvy serve
```

`serve` listens on `127.0.0.1:8080`. Put a web server such as Caddy or nginx in front of it to handle HTTPS. `GET /health` tells you if it is up.

### On Cloudflare Workers (free tier)

Cenvy can run 24/7 on Cloudflare Workers with a SQLite Durable Object (`crates/cf-worker`), so you do not need to leave a computer running. You need a free Cloudflare account, Node.js, Rust 1.91+ with `wasm32-unknown-unknown`, and `worker-build` (`cargo install worker-build --locked`).

```bash
cd crates/cf-worker
npx wrangler login
npx wrangler deploy
npx wrangler secret put TELEGRAM_BOT_TOKEN
npx wrangler secret put TELEGRAM_WEBHOOK_SECRET
npx wrangler secret put PROXY_ENCRYPTION_KEY_B64
```

Then point Telegram at your Worker URL (and register commands):

```bash
cenvy set-webhook https://cenvy.<your-subdomain>.workers.dev/webhook
cenvy set-commands
```

To move an existing local `cenvy.db` onto Cloudflare, export a snapshot with `python crates/cf-worker/scripts/export_db.py cenvy.db snap.json`, temporarily set `ADMIN_MIGRATE_SECRET` (32–256 chars `[A-Za-z0-9_-]`, e.g. from `cenvy keygen`), POST `snap.json` to `/admin/import` with the `x-cenvy-admin-token` header, and delete both `ADMIN_MIGRATE_SECRET` and `snap.json` right after.

## Use it

1. Open your bot and tap **New Plan**.
2. Answer a few questions: name, price, bill day, and the PayNow number or UEN to pay to.
3. Share the invite. Friends join with one tap.
4. On bill day everyone gets their share and a QR. They pay, tap **I Paid**, and can attach a screenshot.
5. Check your bank app and tap **Confirm**.

How often it bills, how the bill is split and when reminders go out are under **Manage**.

If someone leaves or you archive the plan, whatever they still owe stays in `/status` until it is paid.

### In a group

Add the bot to the group and send `/newplan` there. If you have a plan already, open it, tap **Manage**, then **Plan & Group**, then **Use in a Group**.

- Everyone in the group sees who is in the plan and what they owe. In DMs, friends see only their own balance.
- Telegram doesn't let bots message people first. Friends who want bills in DMs too tap **Get DMs** once.
- **Members** shows where each person gets their bills: in the group, by DM, both, or nowhere. You hear about it when a bill couldn't reach someone.
- Cenvy doesn't have to be an admin. If it is one, it knows for sure who is in the group, and it can delete the PayNow number you type there.

## Commands

| Command | What it does |
| :--- | :--- |
| `/newplan` | Create a plan |
| `/status` | See plans, balances and your QR |
| `/addmember` | Add a friend to a plan (host) |
| `/editplan` | Change, pause or archive a plan (host) |
| `/credit 15.00` | Reply to a friend to log money they paid early (host) |
| `/snooze` | Stop your reminders for 48 hours |
| `/export` | Download the ledger as a CSV |
| `/forget` | Erase your data (asks first) |
| `/cancel` | Stop what you're setting up |
| `/help` | Show this list |

## Settings

These go in `.env`. All of them are optional.

| Setting | Default | What it does |
| :--- | :--- | :--- |
| `BILLING_HOUR_SGT` | `9` | Hour of the day, Singapore time, when bills and reminders start going out |
| `CENVY_DB_PATH` | `cenvy.db` | Where the database is kept. Starts in the folder you run Cenvy in |
| `CENVY_BIND_ADDR` | `127.0.0.1:8080` | Address that `cenvy serve` listens on. The Docker image uses `0.0.0.0:8080` |
| `CRON_BATCH_LIMIT` | `20` (`12` on Workers) | Most messages sent in one round, up to 25 (`15` on Workers) |
| `BOT_USERNAME` | asked from Telegram | Bot username. On native/Docker, used only if Telegram can't be reached at the start; on Workers, skips the cold-start `getMe` call |
| `TELEGRAM_API_URL` | `https://api.telegram.org` | Only for people who run their own Bot API server |

Put a value in quotes if it has a `#` after a space. If you pass settings with Docker's `--env-file`, leave out quotes and comments.

Cenvy checks for bills and reminders every 15 minutes. Change that with `--cron-secs`, for example `cenvy poll --cron-secs 300`.

To check that your bank app reads the QR codes, run `cenvy generate-test-qrs --mobile +6591234567` with your own number and scan the pictures it makes.

## Your data

- Everything is in one database file on your machine. Nothing is sent anywhere except Telegram.
- PayNow numbers are encrypted in it, and messages only ever show part of the number. The QR itself has to contain the full number, so your bank app can read it.
- For a plan in a group, it also saves which people who use Cenvy are in that group.
- `/forget` erases someone's name, username and PayNow details, and turns off their DMs, after asking first. The amounts stay, listed under "Former Member", so the other balances still add up.
- Keep the database file to yourself. On Linux and macOS, Cenvy creates it so that only your user can open it.
- To back up, stop Cenvy, then copy `.env` and every file whose name starts with `cenvy.db`.

## Build from source

```bash
git clone https://github.com/wangwavy/cenvy
cd cenvy
cargo run --release -p runtime --bin cenvy -- setup
cargo run --release -p runtime --bin cenvy -- poll
```

Before sending a change, run:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
cargo clippy --manifest-path crates/cf-worker/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo fmt --manifest-path crates/cf-worker/Cargo.toml --check
```

## License

Cenvy is source available under the [Functional Source License](./LICENSE.md) (FSL-1.1-MIT).

- **You can** read it, run it, change it, host your own copy, and use it at work.
- **You can't** offer it, or a changed version of it, to others as a commercial product or service that competes with Cenvy.
- **Two years after a version is released**, that version becomes available under the MIT license too.

This is only a summary. What counts is the text in [LICENSE.md](./LICENSE.md).

## Trademarks

PayNow is a registered trademark of The Association of Banks in Singapore (ABS). Cenvy is an independent project and is not affiliated with or endorsed by ABS, any bank, Spotify, Netflix or Apple.
