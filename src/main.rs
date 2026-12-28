mod apple;
mod convert;
mod deezer;
mod files;
mod history;
mod job;
mod matcher;
mod model;
mod net;
mod oauth;
mod provider;
mod schedule;
mod setup;
mod spotify;
mod store;
mod sync;
mod tidal;
mod ui;
mod youtube;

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
use sync::{Pair, Sync, pair_up};
use ui::{Live, bold, brand, dim};

/// Move your music between Spotify, Deezer, YouTube Music, Tidal and Apple Music.
///
/// Just run `nullconvert spotify deezer` and pick your playlists. Run the same
/// thing again later and only new tracks are added.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Where the playlists are now
    from: Option<Service>,
    /// Where they should go. More than one is fine: deezer,tidal
    #[arg(value_parser = Targets::parse, value_name = "TO")]
    to: Option<Targets>,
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

/// One or more services, separated by commas.
#[derive(Clone)]
struct Targets(Vec<Service>);

impl Targets {
    fn parse(text: &str) -> Result<Self, String> {
        let mut found = Vec::new();
        for name in text.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let service = <Service as clap::ValueEnum>::from_str(name, true)
                .map_err(|_| format!("choose from {}", Service::ALL.map(Service::slug).join(", ")))?;
            if !found.contains(&service) {
                found.push(service);
            }
        }
        if found.is_empty() { Err("name at least one service".into()) } else { Ok(Targets(found)) }
    }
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
    /// Keep playlists matched, also when songs are removed
    Sync {
        #[command(subcommand)]
        action: Option<SyncAction>,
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

#[derive(Subcommand)]
enum SyncAction {
    /// Start keeping playlists in sync
    Add {
        from: Service,
        to: Service,
        /// Playlist links or names (leave out to pick from a list)
        playlists: Vec<String>,
        /// All your own playlists
        #[arg(short, long)]
        all: bool,
        /// Your liked songs
        #[arg(short, long)]
        liked: bool,
        /// Copy changes in both directions
        #[arg(short, long)]
        both: bool,
        /// Make the new playlists public (they are private otherwise)
        #[arg(short, long)]
        public: bool,
    },
    /// Update everything now (the same as just `sync`)
    Run {
        /// Only show what would change
        #[arg(short, long)]
        dry_run: bool,
        /// Go ahead even when most songs of a playlist disappeared
        #[arg(short, long)]
        force: bool,
        #[arg(long, hide = true)]
        unattended: bool,
    },
    /// Show what is kept in sync
    List,
    /// Stop syncing; both playlists stay as they are
    Remove {
        /// The number shown by `sync list`
        number: usize,
    },
    /// Do it automatically
    Schedule {
        /// How often
        #[arg(value_enum)]
        every: Every,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Every {
    #[value(name = "30m")]
    HalfHour,
    #[value(name = "1h")]
    Hour,
    #[value(name = "6h")]
    SixHours,
    #[value(name = "daily")]
    Day,
    #[value(name = "off")]
    Off,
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
    if let Some(Command::Sync { action: Some(SyncAction::Run { unattended: true, .. }) }) = &cli.command {
        ui::unattended();
    }
    let reading = matches!(
        cli.command,
        Some(Command::History | Command::Sync { action: Some(SyncAction::List | SyncAction::Schedule { .. }) })
    );
    let lock = store.lock()?;
    if lock.is_none() && !reading {
        bail!("nullconvert is already running. Try again when it's done");
    }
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
                Service::Youtube => c.youtube_cookie = None,
                Service::Tidal => c.tidal = None,
                Service::Apple => c.apple = None,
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
            let target = [connect(to, store).await?];
            let everything = Selection { all: true, ..Selection::default() };
            return transfer(&source, &target, &everything, &options, store).await;
        }
        Some(Command::Sync { action }) => return sync(action, store).await,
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

    let to = cli.to.map(|t| t.0);
    ui::logo(
        cli.from.unwrap_or(Service::Spotify).color(),
        to.as_ref().and_then(|t| t.last()).copied().unwrap_or(Service::Deezer).color(),
    );
    let from = match cli.from {
        Some(service) => service,
        None if ui::interactive() => Select::new("Where is your music now?", Service::ALL.to_vec()).prompt()?,
        None => bail!("say where to convert from and to, like `nullconvert spotify deezer`"),
    };
    let to = match to {
        Some(to) => to,
        None if ui::interactive() => {
            let rest: Vec<Service> = Service::ALL.into_iter().filter(|s| *s != from).collect();
            vec![Select::new("Where should it go?", rest).prompt()?]
        }
        None => bail!("say where to convert to as well, like `nullconvert {} deezer`", from.slug()),
    };
    if to.contains(&from) {
        bail!("{from} to {from} is the same place");
    }
    let source = connect(from, store).await?;
    let mut targets = Vec::new();
    for service in to {
        targets.push(connect(service, store).await?);
    }
    transfer(source.as_ref(), &targets, &cli.selection, &cli.options, store).await
}

async fn connect(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    let provider = setup::connect(service, store).await?;
    ui::done(&format!("{} as {}", brand(service), bold(provider.account())));
    Ok(provider)
}

async fn transfer(
    from: &dyn Provider,
    targets: &[Box<dyn Provider + '_>],
    selection: &Selection,
    options: &Options,
    store: &Store,
) -> Result<bool> {
    let live = Live::spinner("Looking through your playlists");
    let mine = from.playlists().await?;
    drop(live);
    let kinds: Vec<Kind> =
        [Kind::Album, Kind::Artist].into_iter().filter(|k| from.has(*k) && targets.iter().any(|t| t.has(*k))).collect();
    let chosen = choose(selection, from, mine, &kinds).await?;

    let started = Instant::now();
    let mut report = Report::default();
    for target in targets {
        let to = target.as_ref();
        println!();
        if targets.len() > 1 {
            println!("  {}", brand(to.service()));
        }
        // One service having a bad day shouldn't keep the others from working.
        match transfer_to(from, to, &chosen, options, store, &mut report).await {
            Ok(()) => {}
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                report.failed += 1;
                ui::fail(&format!("{e:#}"));
            }
        }
    }
    report.print(store, started, options.dry_run)?;
    if report.added > 0 {
        ui::note("Changed your mind? nullconvert undo");
    }
    Ok(report.failed == 0)
}

fn warn_exposed(to: &dyn Provider) {
    if to.exposes() {
        ui::warn(&format!("{} has no private playlists: anyone with the link to a new one can open it", to.service()));
    }
}

async fn transfer_to(
    from: &dyn Provider,
    to: &dyn Provider,
    chosen: &[Thing],
    options: &Options,
    store: &Store,
    report: &mut Report,
) -> Result<()> {
    let live = Live::spinner(&format!("Looking at {}", to.service()));
    let existing: HashMap<_, _> = to.playlists().await?.into_iter().map(|p| (p.id.clone(), p)).collect();
    drop(live);
    if !options.dry_run && !options.public {
        warn_exposed(to);
    }
    let job = Job {
        from,
        target: Target { to, existing: &existing, store, public: options.public, fresh: options.new },
        ask: ui::interactive() && !options.yes,
        dry_run: options.dry_run,
    };
    for (i, thing) in chosen.iter().enumerate() {
        let result = match thing {
            Thing::Playlist(playlist) => job.convert(playlist, report).await,
            Thing::Library(kind) if to.has(*kind) => job.convert_library(*kind, report).await,
            Thing::Library(kind) => {
                ui::warn(&format!("{}: not possible on {}", library_name(*kind), to.service()));
                Ok(())
            }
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
    Ok(())
}

async fn export(from: Service, selection: &Selection, format: Format, output: &std::path::Path, store: &Store) -> Result<bool> {
    ui::logo(from.color(), Service::File.color());
    let source = connect(from, store).await?;
    let mine = source.playlists().await?;
    let chosen = choose(selection, source.as_ref(), mine, &[]).await?;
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
    // What was taken back must not look like something the user removed.
    let touched = run.playlists();
    let made: HashSet<(Service, &str)> = run.created();
    store.edit_syncs(|pairs| {
        pairs.retain(|p| {
            let gone = [&p.from, &p.to].iter().any(|s| made.contains(&(s.service, s.id.as_str())));
            if gone {
                remarks.push(format!("No longer syncing {}", p.name));
            }
            !gone
        });
        for pair in pairs {
            if [&pair.from, &pair.to].iter().any(|s| touched.contains(&(s.service, s.id.as_str()))) {
                pair.known.clear();
            }
        }
    })?;
    for remark in remarks {
        ui::warn(&remark);
    }
    ui::done("Undone");
    Ok(true)
}

async fn sync(action: Option<SyncAction>, store: &Store) -> Result<bool> {
    let action = action.unwrap_or(SyncAction::Run { dry_run: false, force: false, unattended: false });
    match action {
        SyncAction::Add { from, to, playlists, all, liked, both, public } => {
            if from == to {
                bail!("{from} to {to} is the same place");
            }
            ui::logo(from.color(), to.color());
            let selection = Selection { playlists, all, liked, ..Selection::default() };
            let source = connect(from, store).await?;
            let target = connect(to, store).await?;
            let live = Live::spinner("Looking through your playlists");
            let mine = source.playlists().await?;
            let existing: HashMap<_, _> = target.playlists().await?.into_iter().map(|p| (p.id.clone(), p)).collect();
            drop(live);
            let chosen = choose(&selection, source.as_ref(), mine, &[]).await?;
            println!();
            if !public {
                warn_exposed(target.as_ref());
            }
            let mut fresh = Vec::new();
            for thing in &chosen {
                let Thing::Playlist(playlist) = thing else { continue };
                let pair = pair_up(playlist, source.as_ref(), target.as_ref(), &existing, store, both, public).await;
                let pair = match pair {
                    Ok(pair) => pair,
                    Err(e) => {
                        ui::fail(&format!("{}: {e:#}", bold(&playlist.name)));
                        continue;
                    }
                };
                let known = store.syncs().into_iter().any(|p| {
                    (p.from == pair.from && p.to == pair.to) || (p.from == pair.to && p.to == pair.from)
                });
                if known {
                    ui::note(&format!("{} is in sync already", playlist.name));
                    continue;
                }
                let index = store.edit_syncs(|pairs| {
                    pairs.push(pair);
                    pairs.len() - 1
                })?;
                fresh.push(index);
            }
            let signed_in = HashMap::from([(from, Ok(source)), (to, Ok(target))]);
            let ok = run_syncs(&fresh, signed_in, false, false, store).await? && !fresh.is_empty();
            if ok {
                ui::note("Update them with `nullconvert sync`, or have it done with `nullconvert sync schedule 6h`");
            }
            Ok(ok)
        }
        SyncAction::Run { dry_run, force, .. } => {
            let all: Vec<usize> = (0..store.syncs().len()).collect();
            if all.is_empty() {
                ui::note("Nothing to sync yet. Start with `nullconvert sync add spotify deezer`");
                return Ok(true);
            }
            run_syncs(&all, HashMap::new(), dry_run, force, store).await
        }
        SyncAction::List => {
            for (i, pair) in store.syncs().iter().enumerate() {
                let when = if pair.last == 0 { "Never ran".into() } else { ago(pair.last) };
                println!("  {} {}  {}", dim(&format!("{}.", i + 1)), title(pair), dim(&format!("{when}: {}", pair.note)));
            }
            if store.syncs().is_empty() {
                ui::note("Nothing yet");
            }
            Ok(true)
        }
        SyncAction::Remove { number } => {
            let removed = store.edit_syncs(|pairs| {
                let index = number.checked_sub(1).filter(|i| *i < pairs.len())?;
                Some(pairs.remove(index))
            })?;
            let Some(pair) = removed else { bail!("there is no number {number}. See `nullconvert sync list`") };
            ui::done(&format!("No longer syncing {}. Both playlists are still there", bold(&pair.name)));
            Ok(true)
        }
        SyncAction::Schedule { every } => {
            let (minutes, text) = match every {
                Every::HalfHour => (30, "every half hour"),
                Every::Hour => (60, "every hour"),
                Every::SixHours => (360, "every 6 hours"),
                Every::Day => (1440, "every day"),
                Every::Off => {
                    schedule::clear()?;
                    ui::done("No longer syncing automatically");
                    return Ok(true);
                }
            };
            schedule::set(minutes)?;
            ui::done(&format!("Syncing {} while this computer is on", bold(text)));
            ui::note("See how it went with `nullconvert sync list`");
            Ok(true)
        }
    }
}

/// Never write to a playlist that was deleted. Playlists of others aren't always listed.
async fn still_there(pair: &Pair, on: [&dyn Provider; 2], present: &mut HashMap<Service, HashSet<String>>) -> Result<()> {
    for (side, provider, written) in [(&pair.from, on[0], pair.both), (&pair.to, on[1], true)] {
        if !written || side.playlist().liked {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = present.entry(side.service) {
            slot.insert(provider.playlists().await?.into_iter().map(|p| p.id).collect());
        }
        if !present[&side.service].contains(&side.id) {
            bail!("the playlist on {} is gone. Stop syncing it with `nullconvert sync remove`", side.service);
        }
    }
    Ok(())
}

/// "Road trip  Spotify → Deezer".
fn title(pair: &Pair) -> String {
    let arrow = if pair.both { "⇄" } else { "→" };
    format!("{}  {} {} {}", bold(&pair.name), brand(pair.from.service), dim(arrow), brand(pair.to.service))
}

async fn run_syncs<'s>(
    which: &[usize],
    mut signed_in: HashMap<Service, Result<Box<dyn Provider + 's>>>,
    dry_run: bool,
    force: bool,
    store: &'s Store,
) -> Result<bool> {
    let mut present: HashMap<Service, HashSet<String>> = HashMap::new();
    let mut ok = true;
    for &index in which {
        let mut pair = store.syncs()[index].clone();
        for service in [pair.from.service, pair.to.service] {
            if let std::collections::hash_map::Entry::Vacant(slot) = signed_in.entry(service) {
                slot.insert(connect(service, store).await);
            }
        }
        let live = Live::spinner(&format!("Comparing {}", bold(&pair.name)));
        let result = match (&signed_in[&pair.from.service], &signed_in[&pair.to.service]) {
            (Ok(from), Ok(to)) => {
                let sync = Sync { from: from.as_ref(), to: to.as_ref(), store, dry_run, force };
                match still_there(&pair, [from.as_ref(), to.as_ref()], &mut present).await {
                    Ok(()) => sync.run(&mut pair).await,
                    Err(e) => Err(e),
                }
            }
            (Err(e), _) | (_, Err(e)) => Err(anyhow::anyhow!("{e:#}")),
        };
        drop(live);
        pair.note = match result {
            Ok(plan) => {
                ui::done(&format!("{}  {}", title(&pair), plan.summary()));
                plan.summary()
            }
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                ok = false;
                ui::fail(&format!("{}: {e:#}", bold(&pair.name)));
                format!("failed: {e:#}")
            }
        };
        if !dry_run {
            pair.last = net::unix();
            store.edit_syncs(|pairs| pairs[index] = pair)?;
            store.flush()?;
        }
    }
    if dry_run {
        ui::note("Dry run: nothing was changed");
    }
    Ok(ok)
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
                let size = if p.count == 0 { String::new() } else { format!(" · {}", count(p.count, "track")) };
                write!(f, "{}{size}{}", p.name, if p.owned { "" } else { " · followed" })
            }
            Thing::Library(_) => write!(f, "★ {}", self.name()),
        }
    }
}

async fn choose(selection: &Selection, source: &dyn Provider, mine: Vec<Playlist>, library: &[Kind]) -> Result<Vec<Thing>> {
    let all = selection.all || selection.everything;
    let mut chosen = Vec::new();
    if selection.liked || selection.everything {
        chosen.push(Thing::Playlist(Playlist::liked()));
    }
    for (wanted, kind) in [(selection.albums, Kind::Album), (selection.artists, Kind::Artist)] {
        if wanted && !library.contains(&kind) {
            bail!("{} can't be converted between these services", library_name(kind).to_lowercase());
        }
        if wanted || (selection.everything && library.contains(&kind)) {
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
        rows.extend(library.iter().copied().map(Thing::Library));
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

