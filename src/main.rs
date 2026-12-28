mod convert;
mod deezer;
mod matcher;
mod model;
mod net;
mod provider;
mod setup;
mod spotify;
mod store;
mod ui;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use inquire::{Confirm, InquireError, MultiSelect, Select, validator::MinLengthValidator};

use convert::{Outcome, Pick, Target};
use model::{Playlist, Service, Track};
use net::Stop;
use provider::Provider;
use store::{Match, Store};
use ui::{Live, Tally, bold, brand, dim, paint};

/// Move playlists between Spotify and Deezer.
///
/// Just run `nullconvert spotify deezer` and pick your playlists. Run the same
/// thing again later and only new tracks are added.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Where the playlists are now
    from: Option<Service>,
    /// Where they should go
    to: Option<Service>,
    /// Playlist links or names (leave out to pick from a list)
    playlists: Vec<String>,

    /// Convert all your own playlists
    #[arg(short, long)]
    all: bool,
    /// Include your liked songs
    #[arg(short, long)]
    liked: bool,
    /// Make new playlists instead of updating the ones from an earlier run
    #[arg(short, long)]
    new: bool,
    /// Make the new playlists public (they are private otherwise)
    #[arg(short, long)]
    public: bool,
    /// Only show what would be found; change nothing
    #[arg(short, long)]
    dry_run: bool,
    /// Don't ask about uncertain matches, skip them
    #[arg(short, long)]
    yes: bool,
    /// No logo animation
    #[arg(long, global = true, env = "NULLCONVERT_NO_ANIMATION", value_parser = clap::builder::FalseyValueParser::new())]
    no_animation: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to a service (again)
    Login { service: Service },
    /// Forget a saved login
    Logout { service: Service },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    ui::init(cli.no_animation);
    let store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            ui::fail(&format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let result = tokio::select! {
        result = run(cli, &store) => result,
        _ = tokio::signal::ctrl_c() => Err(InquireError::OperationInterrupted.into()),
    };
    // Whatever happened, keep the matches found so far.
    let saved = store.flush();
    match result.and_then(|ok| saved.map(|()| ok)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => match e.downcast_ref() {
            Some(InquireError::OperationInterrupted | InquireError::OperationCanceled) => {
                println!();
                ui::note("Stopped. Matches found so far are kept for next time");
                ExitCode::from(130)
            }
            _ => {
                ui::fail(&format!("{e:#}"));
                ExitCode::FAILURE
            }
        },
    }
}

/// `Ok(false)` when something went wrong that was already reported.
async fn run(cli: Cli, store: &Store) -> Result<bool> {
    match cli.command {
        Some(Command::Login { service }) => {
            if !ui::interactive() {
                bail!("signing in needs a terminal");
            }
            let provider = setup::login(service, store).await?;
            ui::done(&format!("Signed in to {} as {}", brand(service), bold(provider.account())));
            return Ok(true);
        }
        Some(Command::Logout { service }) => {
            store.edit_credentials(|c| match service {
                Service::Spotify => c.spotify = None,
                Service::Deezer => c.deezer_arl = None,
            })?;
            ui::done(&format!("Forgot your {} login", brand(service)));
            return Ok(true);
        }
        None => {}
    }

    let ends = (cli.from, cli.to);
    ui::logo(
        ends.0.unwrap_or(Service::Spotify).color(),
        ends.1.or(ends.0.map(other)).unwrap_or(Service::Deezer).color(),
    );
    let from = match ends.0 {
        Some(service) => service,
        None if ui::interactive() => Select::new("Where are your playlists now?", Service::ALL.to_vec()).prompt()?,
        None => bail!("say where to convert from and to, like `nullconvert spotify deezer`"),
    };
    let to = ends.1.unwrap_or(other(from));
    if from == to {
        bail!("{from} to {to} is the same place. Try `nullconvert {} {}`", from.slug(), other(from).slug());
    }

    let source = setup::connect(from, store).await?;
    ui::done(&format!("{} as {}", brand(from), bold(source.account())));
    let target = setup::connect(to, store).await?;
    ui::done(&format!("{} as {}", brand(to), bold(target.account())));

    let live = Live::spinner("Looking through your playlists");
    let mine = source.playlists().await?;
    let existing: HashMap<_, _> = target.playlists().await?.into_iter().map(|p| (p.id.clone(), p)).collect();
    drop(live);
    let chosen = choose(&cli, source.as_ref(), mine).await?;
    println!();

    let job = Job {
        from: source.as_ref(),
        target: Target { to: target.as_ref(), existing: &existing, store, public: cli.public, fresh: cli.new },
        ask: ui::interactive() && !cli.yes,
        dry_run: cli.dry_run,
    };
    let started = Instant::now();
    let mut report = Report::default();
    for (i, playlist) in chosen.iter().enumerate() {
        match job.convert(playlist, &mut report).await {
            Ok(()) => store.flush()?,
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                report.failed += 1;
                ui::fail(&format!("{}: {e:#}", bold(&playlist.name)));
                if e.is::<Stop>() {
                    let left = chosen.len() - i - 1;
                    if left > 0 {
                        ui::warn(&format!("{left} more not started"));
                    }
                    break;
                }
            }
        }
    }
    report.print(store, started, cli.dry_run)?;
    Ok(report.failed == 0)
}

fn other(service: Service) -> Service {
    match service {
        Service::Spotify => Service::Deezer,
        Service::Deezer => Service::Spotify,
    }
}

/// A playlist in the selection list.
struct Row(Playlist);

impl fmt::Display for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = &self.0;
        if p.liked {
            return write!(f, "♥ {}", p.name);
        }
        write!(f, "{} · {} tracks{}", p.name, p.count, if p.owned { "" } else { " · followed" })
    }
}

async fn choose(cli: &Cli, source: &dyn Provider, mine: Vec<Playlist>) -> Result<Vec<Playlist>> {
    let mut chosen = Vec::new();
    if cli.liked {
        chosen.push(Playlist::liked());
    }
    for wanted in &cli.playlists {
        chosen.push(match source.playlist_at(wanted).await? {
            Some(playlist) => playlist,
            None => by_name(wanted, &mine)?,
        });
    }
    if cli.all {
        chosen.extend(mine.iter().filter(|p| p.owned).cloned());
    }
    if chosen.is_empty() && !cli.all {
        if !ui::interactive() {
            bail!("say which playlists: add links or names, --all or --liked");
        }
        let rows = std::iter::once(Playlist::liked()).chain(mine).map(Row).collect();
        chosen = MultiSelect::new("Which playlists?", rows)
            .with_help_message("space to pick, → for all, type to search, enter to start")
            .with_page_size(12)
            .with_validator(MinLengthValidator::new(1).with_message("Pick at least one with space"))
            .with_formatter(&|picked| match picked {
                [one] => one.value.0.name.clone(),
                many => format!("{} playlists", many.len()),
            })
            .prompt()?
            .into_iter()
            .map(|row| row.0)
            .collect();
    }
    let mut seen = std::collections::HashSet::new();
    chosen.retain(|p| seen.insert(p.id.clone()));
    if chosen.is_empty() {
        bail!("there are no playlists to convert");
    }
    Ok(chosen)
}

fn by_name(wanted: &str, mine: &[Playlist]) -> Result<Playlist> {
    if wanted.contains("://") {
        bail!("that isn't a playlist link of the service you're converting from: {wanted}");
    }
    let same: Vec<_> = mine.iter().filter(|p| p.name.to_lowercase() == wanted.to_lowercase()).collect();
    match same[..] {
        [one] => Ok(one.clone()),
        [] => {
            let close = |p: &&Playlist| (strsim::jaro_winkler(&p.name.to_lowercase(), &wanted.to_lowercase()) * 1000.0) as u32;
            match mine.iter().max_by_key(close).filter(|p| close(p) > 800) {
                Some(p) => bail!("no playlist called \"{wanted}\". Did you mean \"{}\"?", p.name),
                None => bail!("no playlist called \"{wanted}\""),
            }
        }
        _ => bail!("{} playlists are called \"{wanted}\". Use the link instead", same.len()),
    }
}

struct Job<'a> {
    from: &'a dyn Provider,
    target: Target<'a>,
    ask: bool,
    dry_run: bool,
}

impl Job<'_> {
    async fn convert(&self, playlist: &Playlist, report: &mut Report) -> Result<()> {
        let (from, to) = (self.from.service(), self.target.to.service());
        let live = Live::spinner(&format!("Reading {}", bold(&playlist.name)));
        let read = self.from.tracks(playlist).await?;
        drop(live);
        let tracks = read.tracks;

        let tally = Arc::new(Tally::default());
        let live = Live::bar(&bold(&playlist.name), tracks.len(), from, to, tally.clone());
        let mut found = convert::find_all(&tracks, self.from, self.target.to, self.target.store, |track, outcome| {
            let counter = if outcome.id().is_some() { &tally.found } else { &tally.open };
            counter.fetch_add(1, Ordering::Relaxed);
            live.step(1, &track.label());
        })
        .await?;
        drop(live);
        if self.ask {
            self.review(playlist, &tracks, &mut found)?;
        }

        let picks: Vec<Pick> = tracks
            .iter()
            .zip(&found)
            .filter_map(|(t, o)| Some(Pick { id: o.id()?.into(), isrc: t.isrc.clone() }))
            .collect();
        let matched = picks.len();
        let mut parts = Vec::new();
        let mut refused = Vec::new();
        let mut targets = Vec::new();
        if self.dry_run {
            parts.push(format!("{matched} of {} found", tracks.len()));
        } else {
            let live = Live::bar(&bold(&playlist.name), matched, from, to, tally);
            let written = self
                .target
                .write(playlist, self.from, picks, |n| live.step(n, &format!("Saving to {to}")))
                .await?;
            drop(live);
            parts.push(format!("{} added", written.added));
            for (n, what) in [(written.present, "already there"), (written.repeated, "repeated")] {
                if n > 0 {
                    parts.push(format!("{n} {what}"));
                }
            }
            report.added += written.added;
            refused = written.refused;
            targets = written.targets;
        }

        let mut lost = 0;
        for (track, outcome) in tracks.into_iter().zip(&found) {
            let why = match outcome {
                Outcome::Unsure(_) => "only similar tracks found",
                Outcome::Missing => "not found",
                Outcome::Exact(id) | Outcome::Close(id) if refused.contains(id) => "refused",
                _ => continue,
            };
            lost += 1;
            report.missing.push(Missing { playlist: playlist.name.clone(), track, why });
        }
        if lost > 0 {
            parts.push(paint(&format!("{lost} left out"), (255, 190, 92)));
        }
        if read.skipped > 0 {
            parts.push(format!("{} not music", read.skipped));
        }
        ui::done(&format!("{}  {}", bold(&playlist.name), parts.join(&dim(" · "))));
        for id in targets {
            println!("    {}", dim(&link(to, &id)));
        }
        Ok(())
    }

    /// Let the user decide on tracks that only have a similar match.
    fn review(&self, playlist: &Playlist, tracks: &[Track], found: &mut [Outcome]) -> Result<()> {
        let unsure = found.iter().filter(|o| matches!(o, Outcome::Unsure(_))).count();
        if unsure == 0 {
            return Ok(());
        }
        let question = format!("{}: {unsure} uncertain. Have a look?", playlist.name);
        let help = "They might be live versions or covers. Say no to leave them out";
        if !Confirm::new(&question).with_default(true).with_help_message(help).prompt()? {
            return Ok(());
        }
        for (track, outcome) in tracks.iter().zip(found) {
            let Outcome::Unsure(candidates) = outcome else { continue };
            let mut options: Vec<Choice> = candidates.iter().cloned().map(|t| Choice(Some(t))).collect();
            options.push(Choice(None));
            let question = format!("{} ({}) is", track.label(), track.length());
            let Some(Choice(Some(pick))) = Select::new(&question, options)
                .with_help_message("enter to choose, esc to leave it out")
                .prompt_skippable()?
            else {
                continue;
            };
            let known = Match { id: pick.id.clone(), exact: false };
            self.target.store.remember(self.from.service(), &track.id, self.target.to.service(), known);
            *outcome = Outcome::Close(pick.id);
        }
        Ok(())
    }
}

struct Choice(Option<Track>);

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(track) => write!(f, "{} ({})", track.label(), track.length()),
            None => f.write_str("None of these"),
        }
    }
}

fn link(service: Service, id: &str) -> String {
    match service {
        Service::Spotify => format!("https://open.spotify.com/playlist/{id}"),
        Service::Deezer => format!("https://www.deezer.com/playlist/{id}"),
    }
}

struct Missing {
    playlist: String,
    track: Track,
    why: &'static str,
}

#[derive(Default)]
struct Report {
    added: usize,
    failed: usize,
    missing: Vec<Missing>,
}

impl Report {
    fn print(&self, store: &Store, started: Instant, dry_run: bool) -> Result<()> {
        const SHOWN: usize = 8;
        if !self.missing.is_empty() {
            println!("\n  {}", bold("Left out"));
            for m in self.missing.iter().take(SHOWN) {
                println!("   {} {} {}", paint("○", (255, 190, 92)), m.track.label(), dim(m.why));
            }
            if self.missing.len() > SHOWN {
                println!("   {}", dim(&format!("and {} more", self.missing.len() - SHOWN)));
            }
            println!("   {}", dim(&format!("Full list: {}", self.save(store)?.display())));
        }
        let seconds = started.elapsed().as_secs();
        println!();
        if dry_run {
            ui::note("Dry run: nothing was changed");
        } else if self.failed == 0 {
            let what = match self.added {
                0 => "Nothing new to add".to_string(),
                1 => "1 track added".to_string(),
                n => format!("{n} tracks added"),
            };
            ui::done(&format!("{} {}", bold(&what), dim(&format!("in {}m {:02}s", seconds / 60, seconds % 60))));
        }
        Ok(())
    }

    fn save(&self, store: &Store) -> Result<PathBuf> {
        let dir = store.dir().join("reports");
        let path = dir.join(format!("left-out-{}.csv", net::unix()));
        // The mark at the start makes Excel read accents correctly.
        let mut csv = String::from("\u{feff}playlist,artist,title,isrc,reason\n");
        for m in &self.missing {
            let cells = [
                &m.playlist,
                &m.track.artists.join(", "),
                &m.track.title,
                m.track.isrc.as_deref().unwrap_or_default(),
                m.why,
            ];
            csv.push_str(&cells.map(csv_cell).join(","));
            csv.push('\n');
        }
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, csv))
            .with_context(|| format!("could not save {}", path.display()))?;
        Ok(path)
    }
}

/// Names come from other people. A leading quote keeps spreadsheets from running
/// one that looks like a formula. Excel splits on semicolons in many countries, so
/// those go too: otherwise the rest of a name could become a cell of its own.
fn csv_cell(text: &str) -> String {
    let text = text.replace([';', '\t', '\r', '\n'], ",");
    let formula = text.trim_start().starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠']);
    format!("\"{}{}\"", if formula { "'" } else { "" }, text.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::csv_cell;

    #[test]
    fn csv_cells_are_inert() {
        assert_eq!(csv_cell("say \"hi\", ok"), "\"say \"\"hi\"\", ok\"");
        assert_eq!(csv_cell("=HYPERLINK(1)"), "\"'=HYPERLINK(1)\"");
        assert_eq!(csv_cell(" @cmd"), "\"' @cmd\"");
        assert_eq!(csv_cell("x;=1+1;y"), "\"x,=1+1,y\"");
    }
}
