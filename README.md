# nullconvert

Move your music between Spotify, Deezer, YouTube Music, Tidal and Apple Music, in any direction, from your terminal.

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

**With Rust**, from this folder: `cargo install --path .`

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

Logins are stored unencrypted in a file only your user account should be able to read, and are only sent to the service they belong to.
Treat the `arl` and the YouTube Music cookie like passwords: the cookie gives access to your Google account.

### What works where

| | Spotify | Deezer | YouTube Music | Tidal | Apple Music |
|---|---|---|---|---|---|
| Interface | official | unofficial | unofficial | official | official |
| Needs | free app, Premium | browser cookie | browser cookie | free app | paid developer account |
| Playlists, liked songs, albums | yes | yes | yes | yes | yes¹ |
| Followed artists | yes | yes | yes | yes | no |
| Undo, and keeping a copy in sync | yes | yes | yes | yes | no² |
| Exact matching by ISRC | yes | yes | no³ | yes | yes |

¹ "Liked songs" are the songs in your Apple Music library.
² Apple doesn't let other apps remove anything. Converting again still adds new songs.
³ YouTube Music doesn't share these codes, so songs are matched by title, artist and length.

Tidal, YouTube Music and Apple Music are new and have been tested without real accounts so far.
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

**Covers** are copied to Spotify. The other services have no known way to set them.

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
nullconvert sync list                                    # what is synced, and how it went
nullconvert sync remove 1                                # stop syncing; both playlists stay
```

Songs you remove on one side are removed on the other side too. In one direction, only the copy changes, and songs you added to the copy yourself stay. The first sync never removes anything.

If most of a playlist suddenly disappears, nullconvert stops and asks you to confirm with `nullconvert sync run --force`. `nullconvert undo` works for syncs too.

The schedule uses what your system already has (Task Scheduler, launchd, systemd or cron), so nothing keeps running in the background.

## How tracks are matched

1. By ISRC, the code that identifies a recording. This is exact.
2. Otherwise by title, artist and length. A live version, remix or cover is never picked silently: you get asked.
3. Whatever is left is listed at the end and saved as a CSV file.

Interrupted or rate-limited? Run the same command again and it continues where it stopped.
Playlists that don't fit on the other side (Deezer holds 2,000 tracks per playlist, YouTube Music 5,000) are split into parts.

## License

MIT
