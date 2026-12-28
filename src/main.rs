mod convert;
mod deezer;
mod files;
mod history;
mod job;
mod matcher;
mod model;
mod net;
mod provider;
mod setup;
mod spotify;
mod store;
mod ui;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use inquire::{Confirm, InquireError, MultiSelect, Select, validator::MinLengthValidator};

use convert::Target;
use files::{Files, Format};
use history::count;
use job::{Job, Report, library_name};
use model::{Kind, Playlist, Service};
use net::Stop;
use provider::Provider;
use store::Store;
use ui::{Live, bold, brand, dim};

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
    #[command(flatten)]
    selection: Selection,
    #[command(flatten)]
    options: Options,
    /// No logo animation
    #[arg(long, global = true, env = "NULLCONVERT_NO_ANIMATION", value_parser = clap::builder::FalseyValueParser::new())]
    no_animation: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

/// What to convert.
#[derive(Args, Default)]
struct Selection {
    /// Playlist links or names (leave out to pick from a list)
    playlists: Vec<String>,
    /// All your own playlists
    #[arg(short, long)]
    all: bool,
    /// Your liked songs
    #[arg(short, long)]
    liked: bool,
    /// Your saved albums
    #[arg(long)]
    albums: bool,
    /// The artists you follow
    #[arg(long)]
    artists: bool,
    /// The whole library: playlists, liked songs, albums and artists
    #[arg(short, long)]
    everything: bool,
}

/// How to write it.
#[derive(Args)]
struct Options {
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
}

#[derive(Subcommand)]
enum Command {
    /// Save playlists as files
    Export {
        from: Service,
        /// Playlist links or names (leave out to pick from a list)
        playlists: Vec<String>,
        /// All your own playlists
        #[arg(short, long)]
        all: bool,
        /// Your liked songs
        #[arg(short, long)]
        liked: bool,
        #[arg(short, long, value_enum, default_value = "csv")]
        format: Format,
        /// Folder to put them in
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
    },
    /// Turn CSV, JSON, M3U or text files into playlists
    Import {
        to: Service,
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        options: Options,
    },
    /// Take back what the last run changed
    Undo {
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
    },
    /// Show what earlier runs changed
    History,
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
                Service::File => {}
            })?;
            ui::done(&format!("Forgot your {} login", brand(service)));
            return Ok(true);
        }
        Some(Command::Export { from, playlists, all, liked, format, output }) => {
            let selection = Selection { playlists, all, liked, ..Selection::default() };
            return export(from, &selection, format, &output, store).await;
        }
        Some(Command::Import { to, files, options }) => {
            let source = Files::open(&files)?;
            ui::logo(Service::File.color(), to.color());
            let target = connect(to, store).await?;
            let everything = Selection { all: true, ..Selection::default() };
            return transfer(&source, target.as_ref(), &everything, &options, store).await;
        }
        Some(Command::Undo { yes }) => return undo(yes, store).await,
        Some(Command::History) => {
            let runs = history::runs(&store.dir().join("history"));
            for run in &runs {
                let on: Vec<_> = run.services().into_iter().map(brand).collect();
                println!("  {} {}  {}", dim(&ago(run.started)), on.join(", "), run.summary());
            }
            if runs.is_empty() {
                ui::note("Nothing yet");
            }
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
        None if ui::interactive() => Select::new("Where is your music now?", Service::ALL.to_vec()).prompt()?,
        None => bail!("say where to convert from and to, like `nullconvert spotify deezer`"),
    };
    let to = ends.1.unwrap_or(other(from));
    if from == to {
        bail!("{from} to {to} is the same place. Try `nullconvert {} {}`", from.slug(), other(from).slug());
    }
    let source = connect(from, store).await?;
    let target = connect(to, store).await?;
    transfer(source.as_ref(), target.as_ref(), &cli.selection, &cli.options, store).await
}

async fn connect(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    let provider = setup::connect(service, store).await?;
    ui::done(&format!("{} as {}", brand(service), bold(provider.account())));
    Ok(provider)
}

async fn transfer(
    from: &dyn Provider,
    to: &dyn Provider,
    selection: &Selection,
    options: &Options,
    store: &Store,
) -> Result<bool> {
    let live = Live::spinner("Looking through your playlists");
    let mine = from.playlists().await?;
    let existing: HashMap<_, _> = to.playlists().await?.into_iter().map(|p| (p.id.clone(), p)).collect();
    drop(live);
    let chosen = choose(selection, from, mine, true).await?;
    println!();

    let job = Job {
        from,
        target: Target { to, existing: &existing, store, public: options.public, fresh: options.new },
        ask: ui::interactive() && !options.yes,
        dry_run: options.dry_run,
    };
    let started = Instant::now();
    let mut report = Report::default();
    for (i, thing) in chosen.iter().enumerate() {
        let result = match thing {
            Thing::Playlist(playlist) => job.convert(playlist, &mut report).await,
            Thing::Library(kind) => job.convert_library(*kind, &mut report).await,
        };
        match result {
            Ok(()) => store.flush()?,
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                report.failed += 1;
                ui::fail(&format!("{}: {e:#}", bold(thing.name())));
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
    report.print(store, started, options.dry_run)?;
    if report.added > 0 {
        ui::note("Changed your mind? nullconvert undo");
    }
    Ok(report.failed == 0)
}

async fn export(from: Service, selection: &Selection, format: Format, output: &std::path::Path, store: &Store) -> Result<bool> {
    ui::logo(from.color(), Service::File.color());
    let source = connect(from, store).await?;
    let mine = source.playlists().await?;
    let chosen = choose(selection, source.as_ref(), mine, false).await?;
    println!();
    for thing in &chosen {
        let Thing::Playlist(playlist) = thing else { continue };
        let live = Live::spinner(&format!("Reading {}", bold(&playlist.name)));
        let read = source.tracks(playlist).await?;
        drop(live);
        let path = files::export(output, format, from, playlist, &read.tracks)?;
        ui::done(&format!("{}  {}", bold(&playlist.name), count(read.tracks.len(), "track")));
        println!("    {}", dim(&path.display().to_string()));
    }
    Ok(true)
}

async fn undo(yes: bool, store: &Store) -> Result<bool> {
    let runs = history::runs(&store.dir().join("history"));
    let Some(run) = runs.first() else {
        ui::note("There is nothing to undo");
        return Ok(true);
    };
    let on: Vec<_> = run.services().into_iter().map(brand).collect();
    println!("\n  {} on {}: {}\n", ago(run.started), on.join(", "), run.summary());
    if !yes {
        if !ui::interactive() {
            bail!("add --yes to undo without being asked");
        }
        if !Confirm::new("Take this back?").with_default(false).prompt()? {
            return Ok(true);
        }
    }
    let mut remarks = Vec::new();
    for service in run.services() {
        let provider = connect(service, store).await?;
        let live = Live::spinner("Taking it back");
        remarks.extend(run.undo(provider.as_ref()).await?);
        drop(live);
    }
    run.close()?;
    for remark in remarks {
        ui::warn(&remark);
    }
    ui::done("Undone");
    Ok(true)
}

/// "5 minutes ago".
fn ago(then: u64) -> String {
    match net::unix().saturating_sub(then) {
        0..=59 => "Just now".into(),
        s @ 60..=3599 => format!("{} ago", count(s as usize / 60, "minute")),
        s @ 3600..=86_399 => format!("{} ago", count(s as usize / 3600, "hour")),
        s => format!("{} ago", count(s as usize / 86_400, "day")),
    }
}

fn other(service: Service) -> Service {
    match service {
        Service::Spotify => Service::Deezer,
        _ => Service::Spotify,
    }
}

/// Something that can be converted.
#[derive(Clone)]
enum Thing {
    Playlist(Playlist),
    Library(Kind),
}

impl Thing {
    fn name(&self) -> &str {
        match self {
            Thing::Playlist(p) => &p.name,
            Thing::Library(kind) => library_name(*kind),
        }
    }
}

/// How it looks in the selection list.
impl fmt::Display for Thing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Thing::Playlist(p) if p.liked => write!(f, "♥ {}", p.name),
            Thing::Playlist(p) => {
                write!(f, "{} · {}{}", p.name, count(p.count, "track"), if p.owned { "" } else { " · followed" })
            }
            Thing::Library(_) => write!(f, "★ {}", self.name()),
        }
    }
}

async fn choose(selection: &Selection, source: &dyn Provider, mine: Vec<Playlist>, library: bool) -> Result<Vec<Thing>> {
    let all = selection.all || selection.everything;
    let mut chosen = Vec::new();
    if selection.liked || selection.everything {
        chosen.push(Thing::Playlist(Playlist::liked()));
    }
    for (wanted, kind) in [(selection.albums, Kind::Album), (selection.artists, Kind::Artist)] {
        if wanted || selection.everything {
            chosen.push(Thing::Library(kind));
        }
    }
    for wanted in &selection.playlists {
        chosen.push(Thing::Playlist(match source.playlist_at(wanted).await? {
            Some(playlist) => playlist,
            None => by_name(wanted, &mine)?,
        }));
    }
    if all {
        chosen.extend(mine.iter().filter(|p| p.owned).cloned().map(Thing::Playlist));
    }
    if chosen.is_empty() && !all {
        if !ui::interactive() {
            bail!("say what to convert: add links or names, --all, --liked or --everything");
        }
        let mut rows = vec![Thing::Playlist(Playlist::liked())];
        if library {
            rows.extend([Thing::Library(Kind::Album), Thing::Library(Kind::Artist)]);
        }
        rows.extend(mine.into_iter().map(Thing::Playlist));
        chosen = MultiSelect::new("What do you want to take along?", rows)
            .with_help_message("space to pick, → for all, type to search, enter to start")
            .with_page_size(12)
            .with_validator(MinLengthValidator::new(1).with_message("Pick at least one with space"))
            .with_formatter(&|picked| match picked {
                [one] => one.value.name().to_string(),
                many => format!("{} picked", many.len()),
            })
            .prompt()?;
    }
    let mut seen = HashSet::new();
    chosen.retain(|t| match t {
        Thing::Playlist(p) => seen.insert(p.id.clone()),
        Thing::Library(_) => true,
    });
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

