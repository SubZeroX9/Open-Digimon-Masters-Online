//! ODMO 2D viewer.
//!
//! Logs into a running ODMO stack like a game client would, keeps the game
//! connection open, and serves a small web page that draws the map around
//! your tamer from the packets the server sends. Click on the map to walk.
//!
//! The viewer ships no game art. With `--music-dir` it can also play the
//! background music from a game client you installed yourself; those files
//! are read from your disk at runtime and are never copied anywhere.

mod http;
mod world;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use odmo_protocol::opcode::game;
use odmo_test_client::{
    Connection, LoginOptions, Payload, access_payload, account_step, character_step, read_frame,
    write_frame,
};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::Mutex;

use crate::world::World;

const USAGE: &str = "\
odmo-viewer: draw a running ODMO stack in your browser

USAGE:
    odmo-viewer [OPTIONS]

LOGIN OPTIONS (same as odmo-test-client):
    --host <HOST>             Account service host            [default: 127.0.0.1]
    --port <PORT>             Account service port            [default: 7029]
    --user <NAME>             Account username                [default: ODMO]
    --password <PASSWORD>     Account password                [default: 123456]
    --pin <PIN>               Secondary password, when the account has one
    --server <ID>             Server id to join               [default: 1]
    --slot <SLOT>             Character slot to enter         [default: first character]
    --create <NAME>           Create a character with this name in a free slot and enter it
    --partner-name <NAME>     Partner name used with --create [default: Partner]
    --character-host <HOST>   Connect here instead of the advertised character host
    --game-host <HOST>        Connect here instead of the advertised game host

VIEWER OPTIONS:
    --listen <ADDR>           Where the web page is served    [default: 127.0.0.1:7880]
    --catalog <FILE>          Catalog with map sizes          [default: data/catalogs/pack03_ground_truth.json]
    --music-dir <DIR>         Folder of .mp3/.wav files to offer as background music,
                              e.g. the Data\\Music folder of a client you installed
    -h, --help                Print this help";

const DEFAULT_CATALOGS: [&str; 2] = [
    "data/catalogs/pack03_ground_truth.json",
    "/app/data/catalogs/pack03_ground_truth.json",
];
const STEP_INTERVAL: Duration = Duration::from_millis(200);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);
const FALLBACK_SPEED: i32 = 600;
const TAMER_HANDLE_FLOOR: u32 = 0x7FFF;
/// Any handle below `TAMER_HANDLE_FLOOR` moves the partner.
const PARTNER_MOVE_HANDLE: u32 = 1;

struct Options {
    login: LoginOptions,
    game_host: Option<String>,
    listen: String,
    catalog: Option<PathBuf>,
    music_dir: Option<PathBuf>,
}

impl Options {
    fn parse() -> anyhow::Result<Option<Self>> {
        let mut options = Self {
            login: LoginOptions {
                client_label: "odmo-viewer".to_string(),
                ..LoginOptions::default()
            },
            game_host: None,
            listen: "127.0.0.1:7880".to_string(),
            catalog: None,
            music_dir: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            if flag == "-h" || flag == "--help" {
                return Ok(None);
            }
            let value = args
                .next()
                .with_context(|| format!("missing value for {flag}"))?;
            if options.login.apply_flag(&flag, value.clone())? {
                continue;
            }
            match flag.as_str() {
                "--game-host" => options.game_host = Some(value),
                "--listen" => options.listen = value,
                "--catalog" => options.catalog = Some(PathBuf::from(value)),
                "--music-dir" => options.music_dir = Some(PathBuf::from(value)),
                other => bail!("unknown option {other}\n\n{USAGE}"),
            }
        }
        Ok(Some(options))
    }
}

/// State shared by the packet reader, the walker and the web server.
pub struct Shared {
    pub world: std::sync::Mutex<World>,
    writer: Mutex<OwnedWriteHalf>,
    pub music_dir: Option<PathBuf>,
}

impl Shared {
    pub fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    async fn send(&self, opcode: i16, payload: &Payload) -> anyhow::Result<()> {
        let mut writer = self.writer.lock().await;
        write_frame(&mut *writer, opcode, payload).await
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Some(options) = Options::parse()? else {
        println!("{USAGE}");
        return Ok(());
    };

    let bounds_catalog = load_map_bounds(options.catalog.as_deref())?;

    let ticket = account_step(&options.login)
        .await
        .context("account service step failed")?;
    let target = character_step(&options.login, &ticket)
        .await
        .context("character service step failed")?;

    let host = options.game_host.as_deref().unwrap_or(&target.host);
    let mut conn = Connection::open("game", host, target.port).await?;
    conn.send(game::INITIAL_INFORMATION, &access_payload(&ticket))
        .await?;
    let initial = conn.expect(&[game::INITIAL_INFO_RESPONSE]).await?;
    let me = world::parse_initial_info(initial.payload).context("reading initial information")?;
    conn.log(format!(
        "entered map {} as '{}' at ({}, {})",
        target.map_id, me.name, me.x, me.y
    ));
    conn.send(game::COMPLEMENTAR_INFORMATION, &Payload::default())
        .await?;

    let bounds = bounds_catalog
        .as_ref()
        .and_then(|catalog| catalog.get(&target.map_id.to_string()))
        .and_then(|entry| {
            Some((
                i32::try_from(entry.get("width")?.as_i64()?).ok()?,
                i32::try_from(entry.get("height")?.as_i64()?).ok()?,
            ))
        });

    let (mut reader, writer) = conn.into_split();
    let shared = Arc::new(Shared {
        world: std::sync::Mutex::new(World::new(target.map_id, bounds, me)),
        writer: Mutex::new(writer),
        music_dir: options.music_dir.clone(),
    });

    // Server -> world.
    let reader_shared = shared.clone();
    tokio::spawn(async move {
        loop {
            match read_frame(&mut reader).await {
                Ok(packet) => reader_shared
                    .world()
                    .apply(packet.packet_type, packet.payload),
                Err(error) => {
                    let mut world = reader_shared.world();
                    world.connected = false;
                    world.note(format!("game connection closed: {error:#}"));
                    break;
                }
            }
        }
    });

    tokio::spawn(keep_alive(shared.clone()));
    tokio::spawn(walker(shared.clone()));

    let listener = TcpListener::bind(&options.listen)
        .await
        .with_context(|| format!("cannot listen on {}", options.listen))?;
    println!(
        "\nviewer ready: open http://{} in your browser",
        browser_address(&options.listen)
    );
    if let Some(dir) = &options.music_dir {
        println!("music folder: {}", dir.display());
    }
    http::serve(listener, shared).await
}

/// `0.0.0.0:7880` is not something a browser can open; show localhost instead.
fn browser_address(listen: &str) -> String {
    match listen.rsplit_once(':') {
        Some(("0.0.0.0" | "[::]", port)) => format!("localhost:{port}"),
        _ => listen.to_string(),
    }
}

fn load_map_bounds(
    explicit: Option<&std::path::Path>,
) -> anyhow::Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => DEFAULT_CATALOGS
            .iter()
            .map(PathBuf::from)
            .find(|path| path.is_file()),
    };
    let Some(path) = path else {
        println!("no map catalog found; the map will be drawn without its borders");
        return Ok(None);
    };
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let catalog: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(catalog
        .get("map_bounds")
        .and_then(|bounds| bounds.as_object())
        .cloned())
}

/// The game service expects some traffic now and then.
async fn keep_alive(shared: Arc<Shared>) {
    let mut ticker = tokio::time::interval(KEEP_ALIVE_INTERVAL);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        if !shared.world().connected {
            return;
        }
        if shared
            .send(game::KEEP_CONNECTION, &Payload::default())
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Walks the tamer toward the clicked target, reporting each step the way
/// the game client does: `[ticks u32][handle u32][x i32][y i32][z f32]`.
/// The partner follows one step behind.
async fn walker(shared: Arc<Shared>) {
    let started = Instant::now();
    let mut ticker = tokio::time::interval(STEP_INTERVAL);
    loop {
        ticker.tick().await;
        let step = {
            let mut world = shared.world();
            if !world.connected {
                return;
            }
            let Some((tx, ty)) = world.target else {
                continue;
            };
            let speed = if world.me.speed > 0 {
                world.me.speed
            } else {
                FALLBACK_SPEED
            };
            let max_step = f64::from(speed) * STEP_INTERVAL.as_secs_f64();
            let (from_x, from_y) = (world.me.x, world.me.y);
            let (dx, dy) = (f64::from(tx - from_x), f64::from(ty - from_y));
            let distance = dx.hypot(dy);
            let (nx, ny) = if distance <= max_step {
                world.target = None;
                (tx, ty)
            } else {
                (
                    from_x + (dx / distance * max_step).round() as i32,
                    from_y + (dy / distance * max_step).round() as i32,
                )
            };
            world.me.x = nx;
            world.me.y = ny;
            (world.me.handle, (nx, ny), (from_x, from_y))
        };

        let (handle, tamer_at, partner_at) = step;
        let ticks = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        let moves = [
            (tamer_move_handle(handle), tamer_at),
            (PARTNER_MOVE_HANDLE, partner_at),
        ];
        for (move_handle, (x, y)) in moves {
            let mut payload = Payload::default();
            payload.u32(ticks);
            payload.u32(move_handle);
            payload.i32(x);
            payload.i32(y);
            payload.f32(0.0);
            if let Err(error) = shared.send(game::TAMER_MOVIMENTATION, &payload).await {
                shared
                    .world()
                    .note(format!("could not send a move: {error:#}"));
                return;
            }
        }
    }
}

/// The game service decides who moved from the handle alone: 0x7FFF and up
/// is the tamer, anything lower is the partner. A tamer whose handle is
/// below that (the server falls back to the character id when none was
/// assigned) is sent in its packed `kind << 16 | handle` form, which the
/// server reads as a tamer.
fn tamer_move_handle(handle: u32) -> u32 {
    if handle >= TAMER_HANDLE_FLOOR {
        handle
    } else {
        (2 << 16) | (handle & 0xFFFF)
    }
}
