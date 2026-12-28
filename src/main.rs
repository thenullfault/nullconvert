use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, atomic::Ordering};
use std::time::Instant;

use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use inquire::{Confirm, CustomType, InquireError, MultiSelect, Select, Text, validator::MinLengthValidator};

use nullconvert::{notify, oauth, podcasts, schedule, setup, share, stats, t, update};
use nullconvert::{files, history, net, ui};
use nullconvert::browse::{Action, Browser, What};
use nullconvert::convert::{Target, find_all};
use nullconvert::files::{Backup, Files, Format};
use nullconvert::fix::Fix;
use nullconvert::history::count;
use nullconvert::lang::{self, tr};
use nullconvert::job::{Job, Report, library_name, playlist_link};
use nullconvert::share::Row;
use nullconvert::stats::List;
use nullconvert::model::{Kind, Playlist, Service};
use nullconvert::net::Stop;
use nullconvert::provider::Provider;
use nullconvert::smart::{Rules, Smart};
use nullconvert::store::Store;
use nullconvert::sync::{Pair, Sync, Went, pair_up};
use nullconvert::tools::{By, Split, Tools};
use nullconvert::ui::{Live, Tally, bold, brand, dim};

/// Move your music between Spotify, Deezer, YouTube Music, Tidal, Apple Music and ListenBrainz.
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
                .map_err(|_| t!("choose from {}", Service::ALL.map(Service::slug).join(", ")))?;
            if !found.contains(&service) {
                found.push(service);
            }
        }
        if found.is_empty() { Err(tr("name at least one service").into()) } else { Ok(Targets(found)) }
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

impl Selection {
    fn is_empty(&self) -> bool {
        self.playlists.is_empty() && ![self.all, self.liked, self.albums, self.artists, self.everything].contains(&true)
    }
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
    /// Save your whole library in one file
    Backup {
        from: Service,
        /// The file to make
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Put a backup back, on any service
    Restore {
        file: PathBuf,
        to: Service,
        /// Everything in the backup is restored, unless you say what
        #[command(flatten)]
        selection: Selection,
        #[command(flatten)]
        options: Options,
    },
    /// Save the podcasts you follow as a file for other podcast apps
    Podcasts {
        from: Service,
        /// The OPML file to make
        #[arg(short, long, default_value = "podcasts.opml")]
        output: PathBuf,
    },
    /// Correct a song that was converted to the wrong one
    Fix {
        from: Service,
        to: Service,
        /// Link or name of the playlist, on the service it came from
        playlist: Option<String>,
        /// Your liked songs
        #[arg(short, long, conflicts_with = "playlist")]
        liked: bool,
        /// Link or title of the song that's wrong
        #[arg(short, long)]
        song: Option<String>,
        /// Link to the right one, or "none" to always leave the song out
        #[arg(short, long)]
        with: Option<String>,
    },
    /// Look through your playlists full-screen
    #[command(visible_alias = "ui")]
    Browse,
    /// Put several playlists together in a new one
    Merge {
        #[command(flatten)]
        which: Which,
        /// Name of the new playlist
        #[arg(short, long)]
        into: Option<String>,
        /// Make it public (it's private otherwise)
        #[arg(short, long)]
        public: bool,
    },
    /// Cut a playlist into several new ones
    Split {
        #[command(flatten)]
        which: Which,
        /// Most songs per playlist
        #[arg(short, long, conflicts_with = "parts", value_parser = clap::value_parser!(u32).range(1..))]
        size: Option<u32>,
        /// Number of playlists
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(2..=100))]
        parts: Option<u32>,
    },
    /// Make a sorted copy of a playlist
    Sort {
        #[command(flatten)]
        which: Which,
        #[arg(short, long, value_enum)]
        by: Option<By>,
        /// From Z to A, or longest first
        #[arg(short, long)]
        reverse: bool,
    },
    /// Remove songs that are in a playlist more than once
    Dedupe {
        #[command(flatten)]
        which: Which,
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
    },
    /// Find songs that can't be played any more
    Check {
        #[command(flatten)]
        which: Which,
        /// Replace them with the same song from another album, where possible
        #[arg(short, long)]
        fix: bool,
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
    },
    /// Keep playlists matched, also when songs are removed
    Sync {
        #[command(subcommand)]
        action: Option<SyncAction>,
    },
    /// Keep playlists that fill themselves by rules
    Smart {
        #[command(subcommand)]
        action: Option<SmartAction>,
    },
    /// See what's in your library: artists, decades, overlap
    Stats {
        /// Where to look. Name more than one to compare them: spotify,deezer
        #[arg(value_parser = Targets::parse, value_name = "SERVICE")]
        on: Targets,
        /// Playlist links or names (everything you have, if you leave this out)
        playlists: Vec<String>,
        /// Your liked songs
        #[arg(short, long)]
        liked: bool,
    },
    /// Make a web page of a playlist, with links for every service
    Share {
        from: Service,
        /// Playlist links or names (leave out to pick from a list)
        playlists: Vec<String>,
        /// Your liked songs
        #[arg(short, long)]
        liked: bool,
        /// Look for exact links on these (all the others you're signed in to, if you leave this out)
        #[arg(long, value_parser = Targets::parse, value_name = "SERVICES")]
        on: Option<Targets>,
        /// Folder to put the page in
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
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
    Login {
        service: Service,
        /// Your browser is on another computer: paste the address you end up on
        #[arg(long, env = "NULLCONVERT_PASTE_LOGIN", value_parser = clap::builder::FalseyValueParser::new())]
        paste: bool,
    },
    /// Forget a saved login
    Logout { service: Service },
    /// Get the newest version of nullconvert
    Update {
        /// Only say whether there is one
        #[arg(short, long)]
        check: bool,
    },
    /// Print what your shell needs to complete commands with tab
    Completions { shell: clap_complete::Shell },
}

/// The playlists to work on.
#[derive(Args)]
struct Which {
    service: Service,
    /// Playlist links or names (leave out to pick from a list)
    playlists: Vec<String>,
    /// All your own playlists
    #[arg(short, long)]
    all: bool,
    /// Your liked songs
    #[arg(short, long)]
    liked: bool,
    /// Only show what would happen
    #[arg(short, long)]
    dry_run: bool,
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
        /// Show a notification when something changed or went wrong
        #[arg(short, long)]
        notify: bool,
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
    /// Keep running and update regularly, for servers and containers
    Watch {
        /// How often
        #[arg(value_enum, default_value = "6h")]
        every: Every,
    },
    /// Do it automatically
    Schedule {
        /// How often
        #[arg(value_enum)]
        every: Every,
        /// Show a notification when something changed or went wrong
        #[arg(short, long)]
        notify: bool,
    },
}

#[derive(Subcommand)]
enum SmartAction {
    /// Make one. It takes songs from your liked songs, unless you say otherwise
    Add {
        service: Service,
        /// Name of the new playlist
        name: String,
        /// Take songs from this playlist: a link or name (more than one is fine)
        #[arg(short, long, value_name = "PLAYLIST")]
        from: Vec<String>,
        /// Take songs from all your own playlists
        #[arg(short, long)]
        all: bool,
        /// Take songs from your liked songs
        #[arg(short, long)]
        liked: bool,
        #[command(flatten)]
        rules: Box<Rules>,
        /// Make it public (it's private otherwise)
        #[arg(short, long)]
        public: bool,
        /// Only show how many songs fit
        #[arg(short, long)]
        dry_run: bool,
    },
    /// Update them now (the same as just `smart`). `sync` does this too
    Run {
        /// Only show what would change
        #[arg(short, long)]
        dry_run: bool,
    },
    /// Show them
    List,
    /// Stop updating one; the playlist stays
    Remove {
        /// The number shown by `smart list`
        number: usize,
    },
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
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
    if let Some(Command::Completions { shell }) = cli.command {
        clap_complete::generate(shell, &mut Cli::command(), "nullconvert", &mut std::io::stdout());
        return ExitCode::SUCCESS;
    }
    lang::init();
    ui::init(cli.no_animation);
    update::tidy();
    if let Some(Command::Sync { action: Some(SyncAction::Watch { every }) }) = cli.command {
        return watch(every).await;
    }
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
                ui::note(tr("Stopped. Matches found so far are kept for next time"));
                ExitCode::from(130)
            }
            _ => {
                ui::fail(&format!("{e:#}"));
                ExitCode::FAILURE
            }
        },
    }
}

/// Sync over and over. In between, other commands can use the data folder.
async fn watch(every: Every) -> ExitCode {
    let Some((minutes, text)) = every.minutes() else {
        ui::fail(tr("say how often: 30m, 1h, 6h or daily"));
        return ExitCode::FAILURE;
    };
    ui::unattended();
    ui::note(&t!("Syncing {}. Ctrl-C stops it", text));
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        let once = async {
            let store = Store::open()?;
            let action = Some(SyncAction::Run { dry_run: false, force: false, notify: false, unattended: true });
            let result = run(Cli { command: Some(Command::Sync { action }), ..Cli::parse_from(["nullconvert"]) }, &store).await;
            store.flush()?;
            result
        };
        // One bad round, like an outage, shouldn't end it.
        tokio::select! {
            result = once => if let Err(e) = result { ui::fail(&format!("{e:#}")) },
            _ = &mut stop => return ExitCode::SUCCESS,
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(u64::from(minutes) * 60)) => {}
            _ = &mut stop => return ExitCode::SUCCESS,
        }
    }
}

impl Every {
    fn minutes(self) -> Option<(u32, &'static str)> {
        Some(match self {
            Every::HalfHour => (30, tr("every half hour")),
            Every::Hour => (60, tr("every hour")),
            Every::SixHours => (360, tr("every 6 hours")),
            Every::Day => (1440, tr("every day")),
            Every::Off => return None,
        })
    }
}

/// `Ok(false)` when something went wrong that was already reported.
async fn run(cli: Cli, store: &Store) -> Result<bool> {
    if let Some(Command::Sync { action: Some(SyncAction::Run { unattended: true, .. }) }) = &cli.command {
        ui::unattended();
    }
    let reading = matches!(
        cli.command,
        Some(
            Command::History
                | Command::Sync { action: Some(SyncAction::List | SyncAction::Schedule { .. }) }
                | Command::Smart { action: Some(SmartAction::List) }
        )
    );
    let lock = store.lock()?;
    if lock.is_none() && !reading {
        bail!("{}", t!("nullconvert is already running. Try again when it's done"));
    }
    match cli.command {
        Some(Command::Login { service, paste }) => {
            if paste {
                oauth::by_hand();
            }
            if !ui::interactive() {
                bail!("{}", t!("signing in needs a terminal"));
            }
            let provider = setup::login(service, store).await?;
            ui::done(&t!("Signed in to {} as {}", brand(service), bold(provider.account())));
            return Ok(true);
        }
        Some(Command::Logout { service }) => {
            store.edit_credentials(|c| match service {
                Service::Spotify => c.spotify = None,
                Service::Deezer => c.deezer_arl = None,
                Service::Youtube => c.youtube_cookie = None,
                Service::Tidal => c.tidal = None,
                Service::Apple => c.apple = None,
                Service::Listenbrainz => c.listenbrainz = None,
                Service::File => {}
            })?;
            ui::done(&t!("Forgot your {} login", brand(service)));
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
            return transfer(&source, &[target.as_ref()], &everything, &options, store).await;
        }
        Some(Command::Backup { from, output }) => return backup(from, output, store).await,
        Some(Command::Restore { file, to, mut selection, options }) => {
            let (source, service, made) = Files::restore(&file)?;
            ui::logo(service.color(), to.color());
            ui::note(&t!("A backup of {}, made {}", service, lower(&ago(made))));
            let target = connect(to, store).await?;
            if selection.is_empty() {
                selection.everything = true;
            }
            return transfer(&source, &[target.as_ref()], &selection, &options, store).await;
        }
        Some(Command::Fix { from, to, playlist, liked, song, with }) => {
            if from == to {
                bail!("{}", t!("{} to {} is the same place", from, to));
            }
            let source = connect(from, store).await?;
            let target = connect(to, store).await?;
            let mine = source.playlists().await?;
            let playlist = match playlist {
                _ if liked => Playlist::liked(),
                Some(wanted) => match source.playlist_at(&wanted).await? {
                    Some(playlist) => playlist,
                    None => by_name(&wanted, &mine)?,
                },
                None if ui::interactive() => {
                    let mut rows = vec![Thing::Playlist(Playlist::liked())];
                    rows.extend(mine.into_iter().map(Thing::Playlist));
                    match Select::new(tr("Which playlist is it in?"), rows).with_page_size(12).prompt()? {
                        Thing::Playlist(playlist) => playlist,
                        Thing::Library(_) => unreachable!("only playlists listed"),
                    }
                }
                None => bail!("{}", t!("say which playlist it's in")),
            };
            let fix = Fix { from: source.as_ref(), to: target.as_ref(), store };
            fix.run(&playlist, song.as_deref(), with.as_deref()).await?;
            return Ok(true);
        }
        Some(Command::Podcasts { from, output }) => return podcasts(from, &output, store).await,
        Some(Command::Update { check }) => return update::run(check).await,
        Some(Command::Completions { .. }) => unreachable!("handled at the start"),
        Some(Command::Browse) => return browse(store).await,
        Some(Command::Merge { which, into, public }) => return tidy(which, Tool::Merge(into), true, public, store).await,
        Some(Command::Split { which, size, parts }) => {
            let how = size.map(|n| Split::Size(n as usize)).or(parts.map(|n| Split::Parts(n as usize)));
            return tidy(which, Tool::Split(how), true, false, store).await;
        }
        Some(Command::Sort { which, by, reverse }) => return tidy(which, Tool::Sort(by, reverse), true, false, store).await,
        Some(Command::Dedupe { which, yes }) => return tidy(which, Tool::Dedupe, yes, false, store).await,
        Some(Command::Check { which, fix, yes }) => return tidy(which, Tool::Check(fix), yes, false, store).await,
        Some(Command::Sync { action }) => return sync(action, store).await,
        Some(Command::Smart { action }) => return smart(action, store).await,
        Some(Command::Stats { on, playlists, liked }) => return stats(&on.0, playlists, liked, store).await,
        Some(Command::Share { from, playlists, liked, on, output }) => {
            let selection = Selection { playlists, liked, ..Selection::default() };
            return share(from, &selection, on.map(|t| t.0), &output, store).await;
        }
        Some(Command::Undo { yes }) => return undo(yes, store).await,
        Some(Command::History) => {
            let runs = history::runs(&store.dir().join("history"));
            for run in &runs {
                let on: Vec<_> = run.services().into_iter().map(brand).collect();
                println!("  {} {}  {}", dim(&ago(run.started)), on.join(", "), run.summary());
            }
            if runs.is_empty() {
                ui::note(tr("Nothing yet"));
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
        None if ui::interactive() => Select::new(tr("Where is your music now?"), Service::ALL.to_vec()).prompt()?,
        None => bail!("{}", t!("say where to convert from and to, like `nullconvert spotify deezer`")),
    };
    let to = match to {
        Some(to) => to,
        None if ui::interactive() => {
            let rest: Vec<Service> = Service::ALL.into_iter().filter(|s| *s != from).collect();
            vec![Select::new(tr("Where should it go?"), rest).prompt()?]
        }
        None => bail!("{}", t!("say where to convert to as well, like `nullconvert {} deezer`", from.slug())),
    };
    if to.contains(&from) {
        bail!("{}", t!("{} to {} is the same place", from, from));
    }
    let source = connect(from, store).await?;
    let mut targets = Vec::new();
    for service in to {
        targets.push(connect(service, store).await?);
    }
    let targets: Vec<&dyn Provider> = targets.iter().map(AsRef::as_ref).collect();
    transfer(source.as_ref(), &targets, &cli.selection, &cli.options, store).await
}

async fn connect(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    let provider = setup::connect(service, store).await?;
    ui::done(&t!("{} as {}", brand(service), bold(provider.account())));
    Ok(provider)
}

async fn transfer(
    from: &dyn Provider,
    targets: &[&dyn Provider],
    selection: &Selection,
    options: &Options,
    store: &Store,
) -> Result<bool> {
    let live = Live::spinner(tr("Looking through your playlists"));
    let mine = from.playlists().await?;
    drop(live);
    let kinds: Vec<Kind> =
        [Kind::Album, Kind::Artist].into_iter().filter(|k| from.has(*k) && targets.iter().any(|t| t.has(*k))).collect();
    let chosen = choose(selection, from, mine, &kinds).await?;
    transfer_all(from, targets, &chosen, options, store).await
}

async fn transfer_all(
    from: &dyn Provider,
    targets: &[&dyn Provider],
    chosen: &[Thing],
    options: &Options,
    store: &Store,
) -> Result<bool> {
    let started = Instant::now();
    let mut report = Report::default();
    for &to in targets {
        println!();
        if targets.len() > 1 {
            println!("  {}", brand(to.service()));
        }
        // One service having a bad day shouldn't keep the others from working.
        match transfer_to(from, to, chosen, options, store, &mut report).await {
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
        ui::note(tr("Changed your mind? nullconvert undo"));
    }
    Ok(report.failed == 0)
}

fn warn_exposed(to: &dyn Provider) {
    if to.exposes() {
        ui::warn(&t!("{} has no private playlists: anyone with the link to a new one can open it", to.service()));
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
    let live = Live::spinner(&t!("Looking at {}", to.service()));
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
                ui::warn(&t!("{}: not possible on {}", library_name(*kind), to.service()));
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
                        ui::warn(&t!("{} more not started", left));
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
    export_all(source.as_ref(), &chosen, format, output).await
}

async fn podcasts(from: Service, output: &std::path::Path, store: &Store) -> Result<bool> {
    let source = connect(from, store).await?;
    if output.exists() {
        bail!("{}", t!("{} exists already", output.display()));
    }
    let shows = source.shows().await?;
    if shows.is_empty() {
        ui::note(tr("You don't follow any podcasts there"));
        return Ok(true);
    }
    let directory = podcasts::Directory::new(&setup::override_host("NULLCONVERT_TEST_ITUNES", podcasts::DIRECTORY.into()))?;
    let (mut found, mut lost) = (Vec::new(), Vec::new());
    let total = shows.len();
    for (i, show) in shows.into_iter().enumerate() {
        let live = Live::spinner(&t!("Looking up {} {}", bold(&show.name), dim(&format!("{}/{total}", i + 1))));
        let feed = directory.feed(&show).await?;
        drop(live);
        match feed {
            Some(feed) => {
                ui::done(&show.name);
                found.push((show, feed));
            }
            None => lost.push(show),
        }
    }
    for show in &lost {
        ui::warn(&format!("{}  {}", show.name, dim(tr("not in the public directory; it may only exist there"))));
    }
    if found.is_empty() {
        bail!("{}", t!("none of your podcasts could be found elsewhere"));
    }
    podcasts::write(output, &found)?;
    println!();
    ui::done(&t!("{} saved in {}", count(found.len(), "podcast"), bold(&output.display().to_string())));
    ui::note(tr("Open that file in another podcast app to follow them there"));
    Ok(true)
}

async fn backup(from: Service, output: Option<PathBuf>, store: &Store) -> Result<bool> {
    ui::logo(from.color(), Service::File.color());
    let source = connect(from, store).await?;
    let path = output.unwrap_or_else(|| format!("{}-backup-{}.json", from.slug(), net::unix()).into());
    if path.exists() {
        bail!("{}", t!("{} exists already", path.display()));
    }
    println!();
    let mut backup = Backup::new(from, net::unix());
    let mut playlists = vec![Playlist::liked()];
    playlists.extend(source.playlists().await?);
    let mut unread = 0;
    for playlist in &playlists {
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let read = source.tracks(playlist).await;
        drop(live);
        match read {
            Ok(read) => {
                backup.put(playlist, &read.tracks);
                ui::done(&format!("{}  {}", bold(&playlist.name), count(read.tracks.len(), "track")));
            }
            Err(e) if e.is::<Stop>() => return Err(e),
            Err(e) => {
                unread += 1;
                ui::fail(&format!("{}: {e:#}", bold(&playlist.name)));
            }
        }
    }
    for (kind, what) in [(Kind::Album, "album"), (Kind::Artist, "artist")] {
        if source.has(kind) {
            let live = Live::spinner(&t!("Reading {}", bold(library_name(kind))));
            let items = source.library(kind).await?;
            drop(live);
            ui::done(&format!("{}  {}", bold(library_name(kind)), count(items.len(), what)));
            backup.put_items(kind, items);
        }
    }
    backup.write(&path)?;
    println!();
    if unread > 0 {
        ui::warn(&t!("{} could not be read and is not in the backup", count(unread, "playlist")));
    }
    ui::done(&t!("Saved in {}", bold(&path.display().to_string())));
    ui::note(tr("Put it back with `nullconvert restore`, on this service or another one"));
    Ok(unread == 0)
}

async fn export_all(source: &dyn Provider, chosen: &[Thing], format: Format, output: &std::path::Path) -> Result<bool> {
    println!();
    for thing in chosen {
        let Thing::Playlist(playlist) = thing else { continue };
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let read = source.tracks(playlist).await?;
        drop(live);
        let path = files::export(output, format, source.service(), playlist, &read.tracks)?;
        ui::done(&format!("{}  {}", bold(&playlist.name), count(read.tracks.len(), "track")));
        println!("    {}", dim(&path.display().to_string()));
    }
    Ok(true)
}

async fn undo(yes: bool, store: &Store) -> Result<bool> {
    let runs = history::runs(&store.dir().join("history"));
    let Some(run) = runs.first() else {
        ui::note(tr("There is nothing to undo"));
        return Ok(true);
    };
    let on: Vec<_> = run.services().into_iter().map(brand).collect();
    println!("\n  {}\n", t!("{} on {}: {}", ago(run.started), on.join(", "), run.summary()));
    if !yes {
        if !ui::interactive() {
            bail!("{}", t!("add --yes to undo without being asked"));
        }
        if !Confirm::new(tr("Take this back?")).with_default(false).prompt()? {
            return Ok(true);
        }
    }
    let mut remarks = Vec::new();
    for service in run.services() {
        let provider = connect(service, store).await?;
        let live = Live::spinner(tr("Taking it back"));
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
                remarks.push(t!("No longer syncing {}", p.name));
            }
            !gone
        });
        for pair in pairs {
            if [&pair.from, &pair.to].iter().any(|s| touched.contains(&(s.service, s.id.as_str()))) {
                pair.known.clear();
            }
        }
    })?;
    store.edit_smart(|all| {
        all.retain(|s| {
            let gone = made.contains(&(s.service, s.id.as_str()));
            if gone {
                remarks.push(t!("No longer updating {}", s.name));
            }
            !gone
        });
        for smart in all {
            // Songs that were put back are still ours, not added by hand.
            for id in run.removed_from(smart.service, &smart.id) {
                if !smart.known.contains(&id) {
                    smart.known.push(id);
                }
            }
        }
    })?;
    for remark in remarks {
        ui::warn(&remark);
    }
    ui::done(tr("Undone"));
    Ok(true)
}

async fn sync(action: Option<SyncAction>, store: &Store) -> Result<bool> {
    let action = action.unwrap_or(SyncAction::Run { dry_run: false, force: false, notify: false, unattended: false });
    match action {
        SyncAction::Add { from, to, playlists, all, liked, both, public } => {
            if from == to {
                bail!("{}", t!("{} to {} is the same place", from, to));
            }
            ui::logo(from.color(), to.color());
            let selection = Selection { playlists, all, liked, ..Selection::default() };
            let source = connect(from, store).await?;
            let target = connect(to, store).await?;
            let live = Live::spinner(tr("Looking through your playlists"));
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
                    ui::note(&t!("{} is in sync already", playlist.name));
                    continue;
                }
                let index = store.edit_syncs(|pairs| {
                    pairs.push(pair);
                    pairs.len() - 1
                })?;
                fresh.push(index);
            }
            let mut signed_in = HashMap::from([(from, Ok(source)), (to, Ok(target))]);
            let ok = run_syncs(&fresh, &mut signed_in, false, false, store).await? && !fresh.is_empty();
            if ok {
                ui::note(tr("Update them with `nullconvert sync`, or have it done with `nullconvert sync schedule 6h`"));
            }
            Ok(ok)
        }
        SyncAction::Watch { .. } => unreachable!("handled at the start"),
        SyncAction::Run { dry_run, force, notify, .. } => {
            let all: Vec<usize> = (0..store.syncs().len()).collect();
            if all.is_empty() && store.smart().is_empty() {
                ui::note(tr("Nothing to sync yet. Start with `nullconvert sync add spotify deezer`"));
                return Ok(true);
            }
            let before = notes(store);
            let result = async {
                let mut signed_in = HashMap::new();
                let synced = run_syncs(&all, &mut signed_in, dry_run, force, store).await?;
                Ok(run_smart(&mut signed_in, dry_run, store).await? && synced)
            }
            .await;
            if notify && !dry_run {
                match &result {
                    Ok(_) => tell(&before, &notes(store)),
                    Err(e) => _ = notify::show(tr("Your playlists could not be synced"), &format!("{e:#}")),
                }
            }
            result
        }
        SyncAction::List => {
            for (i, pair) in store.syncs().iter().enumerate() {
                let when = if pair.last == 0 { tr("Never ran").into() } else { ago(pair.last) };
                println!("  {} {}  {}", dim(&format!("{}.", i + 1)), title(pair), dim(&format!("{when}: {}", pair.note)));
            }
            if store.syncs().is_empty() {
                ui::note(tr("Nothing yet"));
            }
            Ok(true)
        }
        SyncAction::Remove { number } => {
            let removed = store.edit_syncs(|pairs| {
                let index = number.checked_sub(1).filter(|i| *i < pairs.len())?;
                Some(pairs.remove(index))
            })?;
            let Some(pair) = removed else { bail!("{}", t!("there is no number {}. See `nullconvert sync list`", number)) };
            ui::done(&t!("No longer syncing {}. Both playlists are still there", bold(&pair.name)));
            Ok(true)
        }
        SyncAction::Schedule { every, notify } => {
            let Some((minutes, text)) = every.minutes() else {
                schedule::clear()?;
                ui::done(tr("No longer syncing automatically"));
                return Ok(true);
            };
            schedule::set(minutes, notify)?;
            ui::done(&t!("Syncing {} while this computer is on", bold(text)));
            ui::note(tr("See how it went with `nullconvert sync list`"));
            Ok(true)
        }
    }
}

/// Name, how it went, and whether that's worth knowing.
type Note = (String, String, Went);

fn notes(store: &Store) -> Vec<Note> {
    let syncs = store.syncs().into_iter().map(|p| (p.name, p.note, p.outcome));
    syncs.chain(store.smart().into_iter().map(|s| (s.name, s.note, s.outcome))).collect()
}

/// Notify about what's worth knowing: changes, and problems that weren't there last time.
fn tell(before: &[Note], after: &[Note]) {
    let lines: Vec<String> = after
        .iter()
        .zip(before)
        .filter(|((_, now, outcome), (_, then, _))| match outcome {
            Went::Same => false,
            Went::Changed => true,
            Went::Failed => now != then,
        })
        .map(|((name, note, _), _)| format!("{name}: {note}"))
        .collect();
    if lines.is_empty() {
        return;
    }
    let mut text = lines.iter().take(3).cloned().collect::<Vec<_>>().join("\n");
    if lines.len() > 3 {
        text.push_str(&t!("\nand {} more", lines.len() - 3));
    }
    let failed = after.iter().any(|(.., outcome)| *outcome == Went::Failed);
    notify::show(if failed { tr("Not all playlists could be synced") } else { tr("Your playlists were synced") }, &text);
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
            bail!("{}", t!("the playlist on {} is gone. Stop syncing it with `nullconvert sync remove`", side.service));
        }
    }
    Ok(())
}

/// "Road trip  Spotify → Deezer".
fn title(pair: &Pair) -> String {
    let arrow = if pair.both { "⇄" } else { "→" };
    format!("{}  {} {} {}", bold(&pair.name), brand(pair.from.service), dim(arrow), brand(pair.to.service))
}

type SignedIn<'s> = HashMap<Service, Result<Box<dyn Provider + 's>>>;

async fn run_syncs<'s>(
    which: &[usize],
    signed_in: &mut SignedIn<'s>,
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
        let live = Live::spinner(&t!("Comparing {}", bold(&pair.name)));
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
        (pair.outcome, pair.note) = match result {
            Ok(plan) => {
                ui::done(&format!("{}  {}", title(&pair), plan.summary()));
                (if plan.is_empty() { Went::Same } else { Went::Changed }, plan.summary())
            }
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                ok = false;
                ui::fail(&format!("{}: {e:#}", bold(&pair.name)));
                (Went::Failed, t!("failed: {}", format!("{e:#}")))
            }
        };
        if !dry_run {
            pair.last = net::unix();
            store.edit_syncs(|pairs| pairs[index] = pair)?;
            store.flush()?;
        }
    }
    if dry_run {
        ui::note(tr("Dry run: nothing was changed"));
    }
    Ok(ok)
}

async fn smart(action: Option<SmartAction>, store: &Store) -> Result<bool> {
    match action.unwrap_or(SmartAction::Run { dry_run: false }) {
        SmartAction::Add { service, name, from, all, liked, rules, public, dry_run } => {
            if *rules == Rules::default() {
                bail!("{}", t!("add at least one rule, like --added 30d or --artist \"Björk\". See `nullconvert smart add --help`"));
            }
            if store.smart().iter().any(|s| s.service == service && s.name == name) {
                bail!("{}", t!("there already is a smart playlist called \"{}\"", name));
            }
            let on = connect(service, store).await?;
            let mine = on.playlists().await?;
            let mut sources = Vec::new();
            for wanted in &from {
                let found = match on.playlist_at(wanted).await? {
                    Some(playlist) => playlist,
                    None => by_name(wanted, &mine)?,
                };
                sources.push((found.id, found.name));
            }
            if !public && !dry_run {
                warn_exposed(on.as_ref());
            }
            let mut smart = Smart {
                service,
                id: String::new(),
                name,
                liked: liked || (sources.is_empty() && !all),
                sources,
                all,
                public,
                rules: *rules,
                known: Vec::new(),
                last: 0,
                note: String::new(),
                outcome: Went::Same,
            };
            let live = Live::spinner(&t!("Making {}", bold(&smart.name)));
            let result = smart.run(on.as_ref(), &smart_ids(store), store, dry_run).await;
            drop(live);
            if !smart.id.is_empty() {
                smart.finish(&result, store)?;
            }
            ui::done(&format!("{}  {}", bold(&smart.name), result?));
            if dry_run {
                ui::note(tr("Dry run: nothing was changed"));
            } else {
                println!("    {}", dim(&playlist_link(service, &smart.id)));
                ui::note(tr("Update it with `nullconvert sync`, or have it done with `nullconvert sync schedule 6h`"));
            }
            Ok(true)
        }
        SmartAction::Run { dry_run } => {
            if store.smart().is_empty() {
                ui::note(tr("No smart playlists yet. Make one with `nullconvert smart add`"));
                return Ok(true);
            }
            let ok = run_smart(&mut HashMap::new(), dry_run, store).await?;
            if dry_run {
                ui::note(tr("Dry run: nothing was changed"));
            }
            Ok(ok)
        }
        SmartAction::List => {
            for (i, smart) in store.smart().iter().enumerate() {
                let when = if smart.last == 0 { tr("Never ran").into() } else { ago(smart.last) };
                let (name, on) = (bold(&smart.name), brand(smart.service));
                println!("  {} {name}  {on}  {}", dim(&format!("{}.", i + 1)), dim(&format!("{when}: {}", smart.note)));
            }
            if store.smart().is_empty() {
                ui::note(tr("Nothing yet"));
            }
            Ok(true)
        }
        SmartAction::Remove { number } => {
            let removed = store.edit_smart(|all| {
                let index = number.checked_sub(1).filter(|i| *i < all.len())?;
                Some(all.remove(index))
            })?;
            let Some(smart) = removed else { bail!("{}", t!("there is no number {}. See `nullconvert smart list`", number)) };
            ui::done(&t!("No longer updating {}. The playlist is still there", bold(&smart.name)));
            Ok(true)
        }
    }
}

fn smart_ids(store: &Store) -> HashSet<String> {
    store.smart().into_iter().map(|s| s.id).collect()
}

/// Update the smart playlists.
async fn run_smart<'s>(signed_in: &mut SignedIn<'s>, dry_run: bool, store: &'s Store) -> Result<bool> {
    let mut ok = true;
    let others = smart_ids(store);
    for mut smart in store.smart() {
        if let std::collections::hash_map::Entry::Vacant(slot) = signed_in.entry(smart.service) {
            slot.insert(connect(smart.service, store).await);
        }
        let live = Live::spinner(&t!("Updating {}", bold(&smart.name)));
        let result = match &signed_in[&smart.service] {
            Ok(on) => smart.run(on.as_ref(), &others, store, dry_run).await,
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        };
        drop(live);
        match &result {
            Ok(note) => ui::done(&format!("{}  {}  {note}", bold(&smart.name), brand(smart.service))),
            Err(e) => {
                ok = false;
                ui::fail(&format!("{}: {e:#}", bold(&smart.name)));
            }
        }
        if !dry_run {
            smart.finish(&result, store)?;
        }
    }
    Ok(ok)
}

async fn stats(on: &[Service], playlists: Vec<String>, liked: bool, store: &Store) -> Result<bool> {
    let mut lists = Vec::new();
    for &service in on {
        let provider = connect(service, store).await?;
        let mine = provider.playlists().await?;
        let nothing = playlists.is_empty() && !liked;
        let selection = Selection { playlists: playlists.clone(), all: nothing, liked: liked || nothing, ..Selection::default() };
        for thing in choose(&selection, provider.as_ref(), mine, &[]).await? {
            let Thing::Playlist(playlist) = thing else { continue };
            let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
            let read = provider.tracks(&playlist).await;
            drop(live);
            match read {
                Ok(read) => lists.push(List { service, name: playlist.name, tracks: read.tracks }),
                Err(e) if e.is::<Stop>() => return Err(e),
                Err(e) => ui::warn(&format!("{}: {e:#}", playlist.name)),
            }
        }
    }
    if lists.iter().all(|l| l.tracks.is_empty()) {
        ui::note(tr("There are no songs there yet"));
    } else if let [service] = on {
        stats::of(&lists).print(*service);
    } else {
        stats::print_comparison(&lists);
    }
    Ok(true)
}

async fn share(from: Service, selection: &Selection, on: Option<Vec<Service>>, output: &std::path::Path, store: &Store) -> Result<bool> {
    let source = connect(from, store).await?;
    let mine = source.playlists().await?;
    let chosen = choose(selection, source.as_ref(), mine, &[]).await?;
    let mut others = Vec::new();
    match on {
        Some(on) => {
            for service in on.into_iter().filter(|s| *s != from) {
                others.push(connect(service, store).await?);
            }
        }
        None => {
            for service in Service::ALL.into_iter().filter(|s| *s != from) {
                let live = Live::spinner(&t!("Connecting to {}", brand(service)));
                let found = setup::try_saved(service, store).await;
                drop(live);
                match found {
                    Ok(found) => others.extend(found),
                    // The page works without it: there will be search links instead.
                    Err(e) => ui::warn(&format!("{service}: {e:#}")),
                }
            }
        }
    }
    println!();
    for thing in chosen {
        let Thing::Playlist(playlist) = thing else { continue };
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let tracks = source.tracks(&playlist).await?.tracks;
        drop(live);
        let mut rows: Vec<Row> = tracks.iter().map(|t| Row { track: t.clone(), links: vec![(from, t.id.clone())] }).collect();
        for to in &others {
            let tally = Arc::new(Tally::default());
            let live = Live::bar(&bold(&playlist.name), tracks.len(), from, to.service(), tally.clone());
            let found = find_all(&tracks, source.as_ref(), to.as_ref(), store, |track, outcome| {
                let counter = if outcome.id().is_some() { &tally.found } else { &tally.open };
                counter.fetch_add(1, Ordering::Relaxed);
                live.step(1, &track.label());
            })
            .await?;
            drop(live);
            for (row, outcome) in rows.iter_mut().zip(found) {
                row.links.extend(outcome.id().map(|id| (to.service(), id.to_string())));
            }
        }
        store.flush()?;
        let path = files::write_new(output, &playlist.name, "html", share::page(&playlist, &rows).as_bytes())?;
        ui::done(&format!("{}  {}", bold(&playlist.name), count(rows.len(), "song")));
        println!("    {}", dim(&path.display().to_string()));
    }
    ui::note(tr("Send the file to someone, or put it on a website. It doesn't mention your account"));
    Ok(true)
}

/// For in the middle of a sentence.
fn lower(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| first.to_lowercase().chain(letters).collect())
}

/// "5 minutes ago".
fn ago(then: u64) -> String {
    match net::unix().saturating_sub(then) {
        0..=59 => tr("Just now").into(),
        s @ 60..=3599 => t!("{} ago", count(s as usize / 60, "minute")),
        s @ 3600..=86_399 => t!("{} ago", count(s as usize / 3600, "hour")),
        s => t!("{} ago", count(s as usize / 86_400, "day")),
    }
}

enum Tool {
    Merge(Option<String>),
    Split(Option<Split>),
    Sort(Option<By>, bool),
    Dedupe,
    Check(bool),
}

async fn tidy(which: Which, tool: Tool, yes: bool, public: bool, store: &Store) -> Result<bool> {
    let Which { service, playlists, all, liked, dry_run } = which;
    let on = connect(service, store).await?;
    let mine = on.playlists().await?;
    let selection = Selection { playlists, all, liked, ..Selection::default() };
    let chosen = choose(&selection, on.as_ref(), mine.clone(), &[]).await?;
    let chosen: Vec<Playlist> = chosen
        .into_iter()
        .filter_map(|t| match t {
            // Found by link, a playlist doesn't always say whose it is.
            Thing::Playlist(p) => Some(mine.iter().find(|m| m.id == p.id).cloned().unwrap_or(p)),
            Thing::Library(_) => None,
        })
        .collect();
    let tools = Tools { on: on.as_ref(), store, dry_run, yes, public };
    use_tool(&tools, tool, &chosen).await
}

async fn use_tool(tools: &Tools<'_>, tool: Tool, chosen: &[Playlist]) -> Result<bool> {
    let missing = |what: &str| anyhow::anyhow!("{}", t!("add {}", what));
    let ask = ui::interactive();
    // Settle the questions first, so the rest can run by itself.
    let tool = match tool {
        Tool::Merge(name) => {
            if chosen.len() < 2 {
                bail!("{}", t!("pick at least two playlists to merge"));
            }
            let names = chosen.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(" + ");
            Tool::Merge(Some(match name {
                Some(name) => name,
                None if ask => Text::new(tr("Name of the new playlist:")).with_default(&names).prompt()?,
                None => names,
            }))
        }
        Tool::Split(None) if ask => {
            let size = CustomType::<usize>::new(tr("Most songs per playlist:"))
                .with_default(100)
                .with_error_message(tr("Type a number"))
                .prompt()?;
            Tool::Split(Some(Split::Size(size.max(1))))
        }
        Tool::Split(None) => return Err(missing(tr("--size 100 or --parts 3"))),
        Tool::Sort(None, reverse) if ask => Tool::Sort(Some(Select::new(tr("In what order?"), By::ALL.to_vec()).prompt()?), reverse),
        Tool::Sort(None, _) => return Err(missing(tr("--by title, artist, album, length, reverse or shuffle"))),
        tool => tool,
    };
    println!();
    if !matches!(tool, Tool::Dedupe | Tool::Check(_)) && !tools.dry_run && !tools.public {
        warn_exposed(tools.on);
    }
    if let Tool::Merge(Some(name)) = &tool {
        tools.merge(chosen, name).await?;
        return Ok(true);
    }
    let mut ok = true;
    for playlist in chosen {
        let result = match &tool {
            Tool::Split(Some(how)) => tools.split(playlist, *how).await,
            Tool::Sort(Some(by), reverse) => tools.sort(playlist, *by, *reverse).await,
            Tool::Check(fix) => tools.check(playlist, *fix).await,
            _ => tools.dedupe(playlist).await,
        };
        match result {
            Ok(()) => {}
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => {
                ok = false;
                ui::fail(&format!("{}: {e:#}", bold(&playlist.name)));
                if e.is::<Stop>() {
                    break;
                }
            }
        }
    }
    if tools.dry_run {
        ui::note(tr("Dry run: nothing was changed"));
    }
    Ok(ok)
}

async fn browse(store: &Store) -> Result<bool> {
    if !ui::interactive() {
        bail!("{}", t!("browsing needs a terminal"));
    }
    let mut browser = Browser::new(store);
    while let Some(action) = browser.choose().await? {
        let touched: Vec<Service> = match &action.what {
            What::Convert(to) => to.clone(),
            _ => vec![action.service],
        };
        store.history.next(net::unix());
        match act(action, &browser, store).await {
            Ok(_) => {}
            // Backing out of a question only goes back to the list.
            Err(e) if matches!(e.downcast_ref(), Some(InquireError::OperationCanceled)) => {}
            Err(e) if e.is::<InquireError>() => return Err(e),
            Err(e) => ui::fail(&format!("{e:#}")),
        }
        store.flush()?;
        for service in touched {
            browser.forget(service);
        }
        println!();
        match Text::new(tr("Press enter to go back")).with_help_message(tr("esc to stop here")).prompt() {
            Ok(_) => {}
            Err(InquireError::OperationCanceled) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

async fn act(action: Action, browser: &Browser<'_>, store: &Store) -> Result<bool> {
    let Action { what, service, playlists } = action;
    if what == What::Login {
        setup::login(service, store).await?;
        return Ok(true);
    }
    let Some(on) = browser.provider(service) else { bail!("{}", t!("{} isn't ready yet", service)) };
    let things = || playlists.iter().cloned().map(Thing::Playlist).collect::<Vec<_>>();
    let tool = match what {
        What::Convert(to) => {
            let mut targets = Vec::new();
            for service in to {
                targets.push(connect(service, store).await?);
            }
            let targets: Vec<&dyn Provider> = targets.iter().map(AsRef::as_ref).collect();
            let options = Options { new: false, public: false, dry_run: false, yes: false };
            return transfer_all(on.as_ref(), &targets, &things(), &options, store).await;
        }
        What::Export => {
            let folder = Text::new(tr("Folder to put them in:")).with_default(".").prompt()?;
            return export_all(on.as_ref(), &things(), Format::Csv, std::path::Path::new(folder.trim())).await;
        }
        What::Merge => Tool::Merge(None),
        What::Split => Tool::Split(None),
        What::Sort => Tool::Sort(None, false),
        What::Check => Tool::Check(true),
        What::Dedupe | What::Login => Tool::Dedupe,
    };
    let tools = Tools { on: on.as_ref(), store, dry_run: false, yes: false, public: false };
    use_tool(&tools, tool, &playlists).await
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
                write!(f, "{}{size}{}", p.name, if p.owned { "" } else { tr(" · followed") })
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
            bail!("{}", t!("{} can't be converted between these services", lower(library_name(kind))));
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
            bail!("{}", t!("say what to convert: add links or names, --all, --liked or --everything"));
        }
        let mut rows = vec![Thing::Playlist(Playlist::liked())];
        rows.extend(library.iter().copied().map(Thing::Library));
        rows.extend(mine.into_iter().map(Thing::Playlist));
        chosen = MultiSelect::new(tr("What do you want to take along?"), rows)
            .with_help_message(tr("space to pick, → for all, type to search, enter to start"))
            .with_page_size(12)
            .with_validator(MinLengthValidator::new(1).with_message(tr("Pick at least one with space")))
            .with_formatter(&|picked| match picked {
                [one] => one.value.name().to_string(),
                many => t!("{} picked", many.len()),
            })
            .prompt()?;
    }
    let mut seen = HashSet::new();
    chosen.retain(|t| match t {
        Thing::Playlist(p) => seen.insert(p.id.clone()),
        Thing::Library(_) => true,
    });
    if chosen.is_empty() {
        bail!("{}", t!("there are no playlists to convert"));
    }
    Ok(chosen)
}

fn by_name(wanted: &str, mine: &[Playlist]) -> Result<Playlist> {
    if wanted.contains("://") {
        bail!("{}", t!("that isn't a playlist link of the service you're converting from: {}", wanted));
    }
    let same: Vec<_> = mine.iter().filter(|p| p.name.to_lowercase() == wanted.to_lowercase()).collect();
    match same[..] {
        [one] => Ok(one.clone()),
        [] => {
            let close = |p: &&Playlist| (strsim::jaro_winkler(&p.name.to_lowercase(), &wanted.to_lowercase()) * 1000.0) as u32;
            match mine.iter().max_by_key(close).filter(|p| close(p) > 800) {
                Some(p) => bail!("{}", t!("no playlist called \"{}\". Did you mean \"{}\"?", wanted, p.name)),
                None => bail!("{}", t!("no playlist called \"{}\"", wanted)),
            }
        }
        _ => bail!("{}", t!("{} playlists are called \"{}\". Use the link instead", same.len(), wanted)),
    }
}

