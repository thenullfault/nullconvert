# nullconvert

Move playlists between Spotify and Deezer, in either direction, from your terminal.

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

Logins are stored unencrypted in a file only your user account should be able to read, and are only sent to the service they belong to.
Treat the `arl` like a password.

## More ways to use it

```sh
nullconvert deezer spotify                       # the other way around
nullconvert spotify deezer "Road trip" "Gym"     # by name
nullconvert spotify deezer https://open.spotify.com/playlist/...
nullconvert spotify deezer --everything          # playlists, liked songs, albums and artists
nullconvert spotify deezer --all --dry-run       # only look, change nothing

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
| `-p`, `--public` | Make new playlists public |
| `-d`, `--dry-run` | Only show what would be found |
| `-y`, `--yes` | Skip uncertain matches without asking |
| `--no-animation` | No logo animation |

`nullconvert login <service>` signs in again, `nullconvert logout <service>` forgets a login.

**Undo** only removes what nullconvert added. A playlist you added songs to yourself is kept.

**Import** reads CSV (also from Exportify, Soundiiz and TuneMyMusic), JSON, M3U, and text files with `Artist - Title` lines.

**Covers** are copied to Spotify. Deezer has no known way to set them.

For scripts, `NULLCONVERT_DEEZER_ARL` replaces the saved Deezer login and `NULLCONVERT_HOME` changes where data is kept.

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
Playlists that don't fit on the other side (Deezer holds 2,000 tracks per playlist) are split into parts.

## License

MIT
