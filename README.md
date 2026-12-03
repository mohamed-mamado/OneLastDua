# 🤲 OneLastDua

When you leave a Discord voice channel, OneLastDua reminds you to read the dua
of *Kaffarat al-Majlis*, the expiation of the gathering.

> سُبْحَانَكَ اللَّهُمَّ وَبِحَمْدِكَ، أَشْهَدُ أَنْ لَا إِلَٰهَ إِلَّا أَنْتَ، أَسْتَغْفِرُكَ وَأَتُوبُ إِلَيْكَ
>
> Glory be to You, O Allah, and praise be to You. I bear witness that there is no god
> but You. I seek Your forgiveness and repent to You.
>
> Jami` at-Tirmidhi 3433, graded sahih by al-Albani. Sources: [الدرر السنية](https://dorar.net/hadith/sharh/77061),
> [sunnah.com](https://sunnah.com/tirmidhi:3433).

**➕ [Add OneLastDua to your server](https://discord.com/oauth2/authorize?client_id=1577787824407576757)**: free, nothing to install.
Then type `/onelastdua` in the server to turn it on for yourself.

⬇️ Prefer to run your own copy? [Download the app](https://github.com/mohamed-mamado/OneLastDua/releases/latest) for
Windows, Mac, or Linux, and follow [Run your own](#run-your-own-optional).

📖 Full guide, with pictures: <https://mohamed-mamado.github.io/OneLastDua/>

## What it does

- **Opt-in only.** Nobody gets anything until they run `/onelastdua` and turn it on.
- **Your choice of where:** a direct message, a server channel, or Telegram.
- **Your choice of when:** after every call, or only after calls of at least 5 minutes to 24 hours.
- **Remind friends:** `/dua-all` posts the dua in the call's chat, mentioning everyone in the call.

## Run your own (optional)

Most people just add our bot. If you prefer your own copy:

1. Create a bot in the [Discord Developer Portal](https://discord.com/developers/applications) and copy its token.
2. [Download](https://github.com/mohamed-mamado/OneLastDua/releases/latest) the zip for Windows, Mac, or Linux (x86_64 or ARM), and unzip it.
3. Double-click the app. It asks for the token, checks it, and offers to run in the
   background and start at every login. Nothing to install, no admin rights needed.
4. On the Developer Portal's **Installation** page, untick **User Install**, add **bot** to the Guild Install scopes
   with the **View Channels** and **Send Messages** permissions, then open the **Install Link**.

On Linux under WSL, keep the app in your Linux home folder (for example `~/onelastdua`), not on a
Windows drive like `/mnt/c`: Windows drives ignore Linux file permissions, so the token could not be kept private.

Telegram is optional: create a bot with [@BotFather](https://t.me/BotFather) and give
its token during setup. The [guide](https://mohamed-mamado.github.io/OneLastDua/) explains every step,
including the "unverified app" warnings on Windows and Mac.

## Privacy and security

- Our bot keeps its data on the maintainers' own computer; your own copy keeps it on yours.
- Stores only what it needs: user and server IDs, settings, the Telegram chat ID if you link
  Telegram, and the start time of a call while you are in it (deleted when you leave, or after
  48 hours at most).
  Never messages, voice, or usernames. Everyone can delete their data with `/onelastdua`.
- **Opens no ports.** It only connects out, encrypted, to Discord and (if turned on)
  Telegram. No tracking, no analytics, no remote control, no automatic updates.
- Full details: [Privacy](https://mohamed-mamado.github.io/OneLastDua/#privacy).

## How light it is

Measured on 2026-12-03 on Linux (WSL 2, x86_64), with the release build.

| | Measured |
| --- | --- |
| App size | about 10 MB (Linux), 10 MB (Windows), one file, nothing to install |
| Memory while running | about 12 MB (the official bot after 1.5 hours online) |
| CPU while idle | 0%: under 1 second of CPU time in 1.5 hours. It only wakes up for events, plus one cleanup an hour. |
| CPU per voice event | about 50 to 60 microseconds |
| Database | about 300 KB for 5,000 users with settings, plus a write-ahead log of up to about 4 MB |

**Load demo:** 200,000 simulated voice events (25,000 people in 50 servers, 5,000 with
reminders on) run through the bot's own code and a real database file. It used about 10 seconds
of CPU in total and at most 5.4 MB of memory for that logic, which kept up to 14,000 people in
voice in memory. Network time is not included: Discord and Telegram are not contacted in the demo.
For scale, a busy server with 100 people makes a few hundred voice events an hour, which costs
about 0.02 seconds of CPU.

## Build from source

Needs [Rust](https://www.rust-lang.org/tools/install) 1.100 or newer.

```sh
cargo build --release
```

The app is `target/release/onelastdua` (`onelastdua.exe` on Windows).

## License

Public domain ([The Unlicense](LICENSE)). Use it, copy it, change it, sell it: no conditions.
