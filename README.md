# nullconvert

Move your music between Spotify, Deezer, YouTube Music, Tidal, Apple Music and ListenBrainz, in any direction, from your terminal.

![Three playlists being converted from Spotify to Deezer in a terminal](site/demo.gif)

**[Website](https://thenullfault.github.io/nullconvert/)** with pictures of every sign-in.

```
nullconvert spotify deezer
```

Pick one or more playlists and watch them go. Run it again later and only new tracks are added.

## Install

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/thenullfault/nullconvert/main/install.ps1 | iex
```

**macOS and Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/thenullfault/nullconvert/main/install.sh | sh
```

**With Homebrew** (macOS and Linux): `brew install thenullfault/tap/nullconvert`

**With Scoop** (Windows): `scoop bucket add thenullfault https://github.com/thenullfault/scoop-bucket`, then `scoop install nullconvert`

**With Rust**: `cargo install --git https://github.com/thenullfault/nullconvert`

Later on, `nullconvert update` gets you the newest version.

For tab completion, add the output of `nullconvert completions bash` (or `zsh`, `fish`, `powershell`, `elvish`) to your shell's startup file.

## The app

Rather have a window with buttons? The app moves playlists, liked songs, albums and artists, and can undo it. It shares its logins and history
with the command.

- **Windows**: [nullconvert-app.exe](https://github.com/thenullfault/nullconvert/releases/latest/download/nullconvert-app.exe)
- **macOS**: still being built; look for the `.dmg` in the [newest release](https://github.com/thenullfault/nullconvert/releases/latest)
- **Linux**: [nullconvert-app.AppImage](https://github.com/thenullfault/nullconvert/releases/latest/download/nullconvert-app.AppImage)
  or [nullconvert-app.deb](https://github.com/thenullfault/nullconvert/releases/latest/download/nullconvert-app.deb)

It isn't signed with a paid certificate, so your system warns about it the first time. On Windows, choose **More info › Run anyway**. On macOS,
try to open it, then go to **System Settings › Privacy & Security** and choose **Open Anyway**.

The app is in English, and doesn't do Apple Music, syncing or smart playlists: use the command for those. It doesn't update itself yet.

## Signing in

You do this once per service. nullconvert walks you through it.

- **Spotify**: make a free app in the [Spotify dashboard](https://developer.spotify.com/dashboard) with redirect URI
  `http://127.0.0.1:8898/callback`, and paste its Client ID. Spotify requires the owner of the app to have Premium.
- **Deezer**: paste the `arl` cookie from your browser. Deezer no longer gives out app keys, so nullconvert uses the same
  private interface as Deezer's web player. That is unofficial: Deezer may change it, and its terms may not allow it.

- **YouTube Music**: paste the `cookie` header from your browser. There is no official interface for apps, so the same
  goes as for Deezer.
- **Tidal**: make a free app in the [Tidal dashboard](https://developer.tidal.com/dashboard) with the same redirect URI, and paste its Client ID.
- **Apple Music**: needs a key from the Apple Developer Program (about $99 a year). Without one, you can still get your
  playlists out: in the Music app, choose File › Library › Export Playlist, and run `nullconvert import spotify playlist.txt`.

- **ListenBrainz**: paste the user token from [your settings](https://listenbrainz.org/settings/). It's free.

Logins are encrypted, with a key kept by Credential Manager on Windows, the Keychain on macOS, or your keyring on Linux
(this needs `secret-tool`, from the package `libsecret-tools` or `libsecret`). Where none of those is available, like on most servers
or when you set `NULLCONVERT_HOME`, they are stored unencrypted in a file only your user account should be able to read.
Programs that run under your account can still get at them. Logins are only sent to the service they belong to.
Treat the `arl` and the YouTube Music cookie like passwords: the cookie gives access to your Google account.

### What works where

| | Spotify | Deezer | YouTube Music | Tidal | Apple Music | ListenBrainz |
|---|---|---|---|---|---|---|
| Interface | official | unofficial | unofficial | official | official | official |
| Needs | free app, Premium | browser cookie | browser cookie | free app | paid developer account | free token |
| Playlists, liked songs | yes | yes | yes | yes | yes¹ | yes |
| Saved albums | yes | yes | yes | yes | yes | no |
| Followed artists | yes | yes | yes | yes | no | no |
| Undo, and keeping a copy in sync | yes | yes | yes | yes | no² | yes |
| Exact matching by ISRC | yes | yes | no³ | yes | yes | to it only⁴ |

¹ "Liked songs" are the songs in your Apple Music library.
² Apple doesn't let other apps remove anything. Converting again still adds new songs.
³ YouTube Music doesn't share these codes, so songs are matched by title, artist and length.
⁴ Through MusicBrainz, which allows one request per second, so long playlists take a while.

ListenBrainz also lists what you played most this month, this year and ever, which you can convert like any other playlist.

Tidal, YouTube Music, Apple Music and ListenBrainz are new and have been tested without real accounts so far.
Please [report](https://github.com/thenullfault/nullconvert/issues) what doesn't work.

## More ways to use it

```sh
nullconvert deezer spotify                       # the other way around
nullconvert spotify deezer,tidal                 # to several services at once
nullconvert spotify deezer "Road trip" "Gym"     # by name
nullconvert spotify deezer https://open.spotify.com/playlist/...
nullconvert spotify deezer --everything          # playlists, liked songs, albums and artists
nullconvert spotify deezer --all --dry-run       # only look, change nothing

nullconvert browse                               # look around full-screen, and do all of this from there

nullconvert undo                                 # take back the last run
nullconvert history                              # what earlier runs changed

nullconvert export spotify --all -o backup       # save playlists as CSV (or -f json, -f m3u)
nullconvert import deezer songs.csv              # turn files into playlists

nullconvert backup spotify                       # your whole library in one file
nullconvert restore spotify-backup-123.json tidal     # put it back, on any service

nullconvert podcasts spotify                     # save the podcasts you follow for another podcast app
```

| Option | |
|---|---|
| `-a`, `--all` | All your own playlists |
| `-l`, `--liked` | Your liked songs (they become liked songs on the other side) |
| `--albums`, `--artists` | Your saved albums, the artists you follow |
| `-e`, `--everything` | All of the above |
| `-n`, `--new` | Make new playlists instead of updating the ones from an earlier run |
| `-p`, `--public` | Make new playlists public. They are private otherwise, except on Tidal: there, anyone with the link can open them |
| `-d`, `--dry-run` | Only show what would be found |
| `-y`, `--yes` | Skip uncertain matches without asking |
| `--no-animation` | No logo animation |

`nullconvert login <service>` signs in again, `nullconvert logout <service>` forgets a login.

**Undo** only removes what nullconvert added. A playlist you added songs to yourself is kept.

**Import** reads CSV (also from Exportify, Soundiiz and TuneMyMusic), JSON, M3U, playlists exported by Apple's Music app, and text files with `Artist - Title` lines.

**Restore** puts back everything in the backup, or only what you name. It makes new playlists and doesn't touch the ones you have; restoring again adds to those.

**Podcasts** are saved as an OPML file, which most podcast apps can open. Their addresses are looked up in Apple's public directory. Only Spotify lets apps see which ones you follow.

**Covers** are copied to Spotify. The other services have no known way to set them.

**Languages**: nullconvert speaks English, Dutch, German, French and Spanish, and follows your system. Set `NULLCONVERT_LANG=en` (or `nl`,
`de`, `fr`, `es`) to choose yourself. Technical errors and `--help` are in English. Corrections and new languages are welcome: it's all in
[`src/lang.txt`](src/lang.txt).

For scripts, `NULLCONVERT_DEEZER_ARL` replaces the saved Deezer login and `NULLCONVERT_HOME` changes where data is kept.

## Tidy up playlists

```sh
nullconvert merge spotify "Road trip" "Gym" --into "Everything"
nullconvert split spotify "Road trip" --size 100    # or --parts 3
nullconvert sort spotify "Road trip" --by artist    # title, album, length, reverse, shuffle
nullconvert dedupe spotify "Road trip"              # remove songs that are in there twice
nullconvert check deezer --all                      # find songs that can't be played any more
nullconvert check deezer --all --fix                # and replace them with the same song from another album
```

Merging, splitting and sorting make new playlists and leave the originals alone. `dedupe` and `check --fix` change the
playlist itself: they show what they found and ask first. `--dry-run` only looks, and `nullconvert undo` takes any of it back.
Songs that are put back or replaced end up at the end of the playlist.

Songs with the same title, artist and length count as duplicates, also when they come from different albums.
Live versions and remixes don't.

## Keep playlists in sync

```sh
nullconvert sync add spotify deezer "Road trip"          # Deezer follows Spotify
nullconvert sync add spotify deezer "Road trip" --both   # changes go both ways
nullconvert sync                                         # update everything now
nullconvert sync schedule 6h                             # do it automatically (30m, 1h, 6h, daily, off)
nullconvert sync schedule 6h --notify                    # and show a notification when something changed or went wrong
nullconvert sync list                                    # what is synced, and how it went
nullconvert sync remove 1                                # stop syncing; both playlists stay
```

Songs you remove on one side are removed on the other side too. In one direction, only the copy changes, and songs you added to the copy yourself stay. The first sync never removes anything.

If most of a playlist suddenly disappears, nullconvert stops and asks you to confirm with `nullconvert sync run --force`. `nullconvert undo` works for syncs too.

The schedule uses what your system already has (Task Scheduler, launchd, systemd or cron), so nothing keeps running in the background.

## Smart playlists

Playlists that fill themselves by rules and stay up to date:

```sh
nullconvert smart add spotify "Fresh finds" --added 30d --not-title live      # liked in the last month
nullconvert smart add spotify "Nineties" --all --released 90s                 # from all your own playlists
nullconvert smart add deezer "Daily fifty" --liked --limit 50 --pick random   # fifty other songs every time
nullconvert smart                                                             # update them now
nullconvert smart list                                                        # and `smart remove 1`
```

Rules: `--artist`, `--not-artist`, `--title`, `--not-title`, `--released`, `--added`, `--shorter`, `--longer`, `--limit`. Songs have to fit all of them.
`nullconvert sync` and the schedule update smart playlists too. Songs you add to one yourself stay in it. YouTube Music and ListenBrainz
don't say when songs were added or released, and Apple Music doesn't let apps remove songs, so it can't keep smart playlists.

## Stats

```sh
nullconvert stats spotify                    # top artists, decades, playlists that share songs
nullconvert stats spotify "Road trip" "Gym"  # only these
nullconvert stats spotify,deezer             # what's on both, and what's only on one
```

## Share a playlist

```sh
nullconvert share spotify "Road trip"
```

makes a web page in which every song has a link for Spotify, Deezer, YouTube Music, Tidal and Apple Music, so it doesn't matter what your
friends use. Exact links come from the services you're signed in to; the others get a search link. It's a single file without any tracking:
send it, or put it on a website.

## On a server

A container can keep your playlists in sync while your computer is off:

```sh
docker run -it --rm -v nullconvert:/data ghcr.io/thenullfault/nullconvert login spotify
docker run -it --rm -v nullconvert:/data ghcr.io/thenullfault/nullconvert login deezer
docker run -it --rm -v nullconvert:/data ghcr.io/thenullfault/nullconvert sync add spotify deezer "Road trip"
docker run -d --name nullconvert --restart unless-stopped -v nullconvert:/data ghcr.io/thenullfault/nullconvert
```

The last one updates every 6 hours; add `sync watch 1h` behind it for another pace (30m, 1h, 6h, daily). To sign in, you open a link on any
computer and paste back the address you end up on. Outside a container, `nullconvert login spotify --paste` does the same over SSH.
**Logins are stored unencrypted in that volume**, so only do this on a server you trust.

## How tracks are matched

1. By ISRC, the code that identifies a recording. This is exact.
2. Otherwise by title, artist and length. A live version, remix or cover is never picked silently: you get asked.
3. Whatever is left is listed at the end and saved as a CSV file.

Got a wrong one? Correct it, and it's remembered:

```sh
nullconvert fix spotify deezer "Road trip"
```

Pick the song, and then the right one from the search results or by pasting a link. It's swapped in that playlist (the new one ends up at
the end) and used in later conversions and syncs. You can also choose to always leave a song out.

Interrupted or rate-limited? Run the same command again and it continues where it stopped.
Playlists that don't fit on the other side (Deezer holds 2,000 tracks per playlist, YouTube Music 5,000) are split into parts.

## License

MIT
