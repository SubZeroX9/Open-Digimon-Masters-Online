//! Headless ODMO test client.
//!
//! Walks the same path a game client takes, without any graphics:
//!
//! 1. account service: handshake, login, optional secondary password,
//!    server list, character-server redirect;
//! 2. character service: transfer ticket, character list, optional
//!    character creation, character selection, game-server redirect;
//! 3. game service: session ticket, initial information, complementary
//!    bootstrap packets.
//!
//! Every step prints what the server answered; the process exits non-zero on
//! the first step that fails. Run `odmo-test-client --help` for options.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use odmo_protocol::opcode::game;
use odmo_test_client::{
    Connection, GameTarget, LoginOptions, Payload, TransferTicket, access_payload, account_step,
    character_step,
};
use tokio::time::{Instant, timeout_at};

const USAGE: &str = "\
odmo-test-client: walk login -> character -> game against a running ODMO stack

USAGE:
    odmo-test-client [OPTIONS]

OPTIONS:
    --host <HOST>             Account service host            [default: 127.0.0.1]
    --port <PORT>             Account service port            [default: 7029]
    --user <NAME>             Account username                [default: ODMO]
    --password <PASSWORD>     Account password                [default: 123456]
    --pin <PIN>               Secondary password, when the account has one
    --server <ID>             Server id to join               [default: 1]
    --slot <SLOT>             Character slot to enter         [default: first character]
    --create <NAME>           Create a character with this name in a free slot and enter it
    --partner-name <NAME>     Partner name used with --create [default: Partner]
    --linger <SECONDS>        How long to collect game bootstrap packets [default: 3]
    --character-host <HOST>   Connect here instead of the character host the server advertises
    --game-host <HOST>        Connect here instead of the game host the server advertises
                              (both are for running inside Docker, where the advertised
                              127.0.0.1 is the client's own container)
    -h, --help                Print this help

Demo accounts seeded by ODMO_SEED_DEMO=1:
    ODMO / 123456             (no secondary password)
    admin / admin, gm / gm    (secondary password 4321: pass --pin 4321)";

#[derive(Debug)]
struct Options {
    login: LoginOptions,
    linger: Duration,
    game_host: Option<String>,
}

impl Options {
    fn parse() -> anyhow::Result<Option<Self>> {
        let mut options = Self {
            login: LoginOptions::default(),
            linger: Duration::from_secs(3),
            game_host: None,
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
                "--linger" => {
                    options.linger = Duration::from_secs(value.parse().context("--linger")?)
                }
                "--game-host" => options.game_host = Some(value),
                other => bail!("unknown option {other}\n\n{USAGE}"),
            }
        }
        Ok(Some(options))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let Some(options) = Options::parse()? else {
        println!("{USAGE}");
        return Ok(());
    };

    let ticket = account_step(&options.login)
        .await
        .context("account service step failed")?;
    let game_target = character_step(&options.login, &ticket)
        .await
        .context("character service step failed")?;
    game_step(&options, &ticket, &game_target)
        .await
        .context("game service step failed")?;

    println!("\nOK: login -> character -> game handoff completed");
    Ok(())
}

async fn game_step(
    options: &Options,
    ticket: &TransferTicket,
    target: &GameTarget,
) -> anyhow::Result<()> {
    let host = options.game_host.as_deref().unwrap_or(&target.host);
    let mut conn = Connection::open("game", host, target.port).await?;

    conn.send(game::INITIAL_INFORMATION, &access_payload(ticket))
        .await?;
    let initial = conn.expect(&[game::INITIAL_INFO_RESPONSE]).await?;
    conn.log(format!(
        "entered the world on map {} (initial info {} bytes)",
        target.map_id,
        initial.payload.len()
    ));

    conn.send(game::COMPLEMENTAR_INFORMATION, &Payload::default())
        .await?;
    let deadline = Instant::now() + options.linger;
    let mut seen: BTreeMap<i16, (usize, usize)> = BTreeMap::new();
    loop {
        match timeout_at(deadline, conn.recv()).await {
            Err(_) => break,
            Ok(Err(error)) => {
                if seen.is_empty() {
                    return Err(error).context("connection closed during bootstrap");
                }
                conn.log(format!("connection ended: {error:#}"));
                break;
            }
            Ok(Ok(packet)) => {
                let entry = seen.entry(packet.packet_type).or_default();
                entry.0 += 1;
                entry.1 += packet.payload.len();
            }
        }
    }
    ensure!(
        !seen.is_empty(),
        "no bootstrap packets arrived within {}s",
        options.linger.as_secs()
    );

    let total: usize = seen.values().map(|(count, _)| count).sum();
    conn.log(format!(
        "bootstrap: {total} packet(s) across {} opcode(s) in {}s:",
        seen.len(),
        options.linger.as_secs()
    ));
    for (opcode, (count, bytes)) in &seen {
        conn.log(format!("  opcode {opcode:>5}  x{count:<3} {bytes} bytes"));
    }
    Ok(())
}
