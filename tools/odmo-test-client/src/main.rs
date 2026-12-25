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
use odmo_protocol::opcode::{account, character, game};
use odmo_protocol::{PacketReader, RawPacket};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

const FRAME_CHECKSUM_XOR: u32 = 0x2B4D_1A3C;
const HANDSHAKE_DEGREE: i16 = 32321;
const MIN_FRAME_LEN: usize = 6;
const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const MAX_CHARACTER_SLOTS: u32 = 4;
/// Equipment block inside each character-list row.
const CHARACTER_LIST_EQUIPMENT_LEN: usize = 1104;

const OP_ACCOUNT_BANNED: i16 = 3308;
const OP_SECONDARY_PASSWORD_CHECK: i16 = 9804;
const OP_CONNECT_CHARACTER_SERVER_ANSWER: i16 = 901;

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
    host: String,
    port: u16,
    user: String,
    password: String,
    pin: Option<String>,
    server_id: i32,
    slot: Option<u32>,
    create: Option<String>,
    partner_name: String,
    linger: Duration,
    character_host: Option<String>,
    game_host: Option<String>,
}

impl Options {
    fn parse() -> anyhow::Result<Option<Self>> {
        let mut options = Self {
            host: "127.0.0.1".to_string(),
            port: 7029,
            user: "ODMO".to_string(),
            password: "123456".to_string(),
            pin: None,
            server_id: 1,
            slot: None,
            create: None,
            partner_name: "Partner".to_string(),
            linger: Duration::from_secs(3),
            character_host: None,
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
            match flag.as_str() {
                "--host" => options.host = value,
                "--port" => options.port = value.parse().context("--port")?,
                "--user" => options.user = value,
                "--password" => options.password = value,
                "--pin" => options.pin = Some(value),
                "--server" => options.server_id = value.parse().context("--server")?,
                "--slot" => options.slot = Some(value.parse().context("--slot")?),
                "--create" => options.create = Some(value),
                "--partner-name" => options.partner_name = value,
                "--linger" => {
                    options.linger = Duration::from_secs(value.parse().context("--linger")?)
                }
                "--character-host" => options.character_host = Some(value),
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

    let ticket = account_step(&options)
        .await
        .context("account service step failed")?;
    let game_target = character_step(&options, &ticket)
        .await
        .context("character service step failed")?;
    game_step(&options, &ticket, &game_target)
        .await
        .context("game service step failed")?;

    println!("\nOK: login -> character -> game handoff completed");
    Ok(())
}

/// Credentials the account service hands out for the next hops.
struct TransferTicket {
    account_id: u32,
    access_code: u32,
    character_host: String,
    character_port: u16,
}

struct GameTarget {
    host: String,
    port: u16,
    map_id: i32,
}

async fn account_step(options: &Options) -> anyhow::Result<TransferTicket> {
    let mut conn = Connection::open("account", &options.host, options.port).await?;

    let mut login = Payload::default();
    login.u32(0); // net version
    login.modern_str(""); // user type
    login.modern_str(&options.user);
    login.modern_str(&options.password);
    login.modern_str("odmo-test-client"); // cpu
    login.modern_str(""); // gpu
    login.u32(0); // ram
    login.modern_str(""); // os
    login.modern_str(""); // mac
    conn.send(account::LOGIN_REQUEST, &login).await?;

    let answer = conn
        .expect(&[account::LOGIN_REQUEST, OP_ACCOUNT_BANNED])
        .await?;
    if answer.packet_type == OP_ACCOUNT_BANNED {
        let mut reader = PacketReader::new(answer.payload);
        let remaining = reader.read_u32()?;
        let reason = reader.read_modern_utf8_string().unwrap_or_default();
        bail!(
            "account '{}' is suspended for {remaining}s: {reason}",
            options.user
        );
    }
    let mut reader = PacketReader::new(answer.payload);
    let status = reader.read_u32()?;
    if status != 0 {
        let reason = match status & 0xFF {
            1 => "user not found",
            2 => "incorrect password",
            4 => "account blocked",
            _ => "unknown reason",
        };
        bail!("login for '{}' rejected: {reason}", options.user);
    }
    let screen = reader.read_u8()?;
    conn.log(format!("login accepted for '{}'", options.user));

    match screen {
        1 => conn.log("no secondary password required"),
        2 => {
            let pin = options.pin.as_deref().with_context(|| {
                format!(
                    "account '{}' has a secondary password: pass it with --pin",
                    options.user
                )
            })?;
            let mut check = Payload::default();
            check.i16(2); // check mode: verify
            check.modern_str(pin);
            conn.send(OP_SECONDARY_PASSWORD_CHECK, &check).await?;
            let result = conn.expect(&[OP_SECONDARY_PASSWORD_CHECK]).await?;
            let code = PacketReader::new(result.payload).read_i32()?;
            ensure!(code == 0, "secondary password rejected (code {code})");
            conn.log("secondary password accepted");
        }
        3 => bail!(
            "account '{}' must set up a secondary password first; this tool does not do that",
            options.user
        ),
        other => bail!("unexpected secondary password screen {other}"),
    }

    conn.send(account::LOAD_SERVER_LIST, &Payload::default())
        .await?;
    let list = conn.expect(&[account::LOAD_SERVER_LIST]).await?;
    let mut reader = PacketReader::new(list.payload);
    let count = reader.read_u8()?;
    conn.log(format!("{count} server(s):"));
    for _ in 0..count {
        let id = reader.read_i32()?;
        let name = reader.read_modern_utf8_string()?;
        let maintenance = reader.read_u8()?;
        let _overloaded = reader.read_u8()?;
        let characters = reader.read_u8()?;
        let _is_new = reader.read_u8()?;
        let _max_slots = reader.read_u8()?;
        let _open_slots = reader.read_u8()?;
        let state = if maintenance != 0 {
            ", maintenance"
        } else {
            ""
        };
        conn.log(format!("  #{id} {name} ({characters} character(s){state})"));
    }

    let mut connect = Payload::default();
    connect.i32(options.server_id);
    conn.send(account::CONNECT_CHARACTER_SERVER, &connect)
        .await?;
    let redirect = conn.expect(&[OP_CONNECT_CHARACTER_SERVER_ANSWER]).await?;
    let mut reader = PacketReader::new(redirect.payload);
    let account_id = reader.read_u32()?;
    let access_code = reader.read_u32()?;
    let character_host = reader.read_modern_utf8_string()?;
    let character_port = u16::try_from(reader.read_u32()?).context("character port")?;
    conn.log(format!(
        "redirected to character service {character_host}:{character_port} (account id {account_id})"
    ));

    Ok(TransferTicket {
        account_id,
        access_code,
        character_host,
        character_port,
    })
}

struct CharacterRow {
    slot: u32,
    id: u32,
    name: String,
}

async fn character_step(options: &Options, ticket: &TransferTicket) -> anyhow::Result<GameTarget> {
    let host = options
        .character_host
        .as_deref()
        .unwrap_or(&ticket.character_host);
    let mut conn = Connection::open("character", host, ticket.character_port).await?;

    conn.send(character::REQUEST_CHARACTERS, &access_payload(ticket))
        .await?;
    let list = conn.expect(&[character::CHARACTER_LIST]).await?;
    let mut characters = parse_character_list(list.payload)?;
    conn.log(format!("{} character(s):", characters.len()));
    for row in &characters {
        conn.log(format!("  slot {} {} (id {})", row.slot, row.name, row.id));
    }

    let mut chosen_slot = options.slot;
    if let Some(name) = &options.create {
        let slot = (0..MAX_CHARACTER_SLOTS)
            .find(|slot| characters.iter().all(|row| row.slot != *slot))
            .context("no free character slot for --create")?;
        let mut create = Payload::default();
        create.u8(u8::try_from(slot)?);
        create.i32(odmo_types::DEFAULT_ALT_TAMER_MODEL_ID);
        create.fixed_utf16(name, 33);
        create.i32(odmo_types::DEFAULT_ALT_PARTNER_MODEL_ID);
        create.fixed_utf16(&options.partner_name, 33);
        conn.send(character::CREATE_CHARACTER, &create).await?;

        let answer = conn
            .expect(&[
                character::CHARACTER_CREATED,
                character::CHARACTER_CREATION_FAILED,
            ])
            .await?;
        if answer.packet_type == character::CHARACTER_CREATION_FAILED {
            let code = PacketReader::new(answer.payload).read_u32()?;
            let reason = if code == 9 {
                "name already taken"
            } else {
                "rejected"
            };
            bail!("creating character '{name}' failed: {reason} (code {code})");
        }
        // Created payload: 16 bytes of handshake words, then [slot u32][id u32].
        let mut reader = PacketReader::new(answer.payload);
        reader.seek(16)?;
        let created_slot = reader.read_u32()?;
        let id = reader.read_u32()?;
        conn.log(format!("created '{name}' in slot {created_slot} (id {id})"));
        characters.push(CharacterRow {
            slot: created_slot,
            id,
            name: name.clone(),
        });
        chosen_slot = Some(created_slot);
    }

    let selected = match chosen_slot {
        Some(slot) => characters
            .iter()
            .find(|row| row.slot == slot)
            .with_context(|| format!("no character in slot {slot}"))?,
        None => characters
            .first()
            .context("account has no characters: pass --create <NAME> to make one")?,
    };

    let mut select = Payload::default();
    select.i32(i32::try_from(selected.slot)?);
    select.u32(selected.id);
    conn.send(character::GET_CHARACTER_POSITION, &select)
        .await?;
    let info = conn.expect(&[character::CONNECT_GAME_SERVER_INFO]).await?;
    let mut reader = PacketReader::new(info.payload);
    let host = reader.read_modern_utf8_string()?;
    let port = u16::try_from(reader.read_i32()?).context("game port")?;
    let map_id = reader.read_i32()?;
    conn.log(format!(
        "selected '{}' -> game service {host}:{port}, map {map_id}",
        selected.name
    ));

    Ok(GameTarget { host, port, map_id })
}

fn parse_character_list(payload: Vec<u8>) -> anyhow::Result<Vec<CharacterRow>> {
    let mut reader = PacketReader::new(payload);
    let count = reader.read_u8()?;
    let _flags1 = reader.read_u8()?;
    let _flags2 = reader.read_u16()?;
    let mut rows = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let slot = reader.read_u32()?;
        let id = reader.read_u32()?;
        let _map_id = reader.read_i16()?;
        let _model = reader.read_i32()?;
        let _level = reader.read_u8()?;
        let name = reader.read_modern_utf8_string()?;
        reader.read_bytes(CHARACTER_LIST_EQUIPMENT_LEN)?;
        let _partner_model = reader.read_i32()?;
        let _partner_level = reader.read_u8()?;
        let _partner_name = reader.read_modern_utf8_string()?;
        let _partner_size = reader.read_i16()?;
        let _trailer = (reader.read_u32()?, reader.read_u16()?, reader.read_u8()?);
        rows.push(CharacterRow { slot, id, name });
    }
    Ok(rows)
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

/// `[xor u32][account id u32][access code u32]`, used by both the character
/// and game services to admit the client.
fn access_payload(ticket: &TransferTicket) -> Payload {
    let mut payload = Payload::default();
    payload.u32(0);
    payload.u32(ticket.account_id);
    payload.u32(ticket.access_code);
    payload
}

#[derive(Default)]
struct Payload(Vec<u8>);

impl Payload {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    fn i16(&mut self, value: i16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn i32(&mut self, value: i32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    /// `[u16 byte length][UTF-8 bytes]`.
    fn modern_str(&mut self, value: &str) {
        let len = u16::try_from(value.len()).unwrap_or(u16::MAX);
        self.0.extend_from_slice(&len.to_le_bytes());
        self.0
            .extend_from_slice(&value.as_bytes()[..usize::from(len)]);
    }
    /// Fixed-width UTF-16LE field, zero padded.
    fn fixed_utf16(&mut self, value: &str, code_units: usize) {
        let mut units: Vec<u16> = value.encode_utf16().take(code_units - 1).collect();
        units.resize(code_units, 0);
        for unit in units {
            self.0.extend_from_slice(&unit.to_le_bytes());
        }
    }
}

struct Connection {
    label: &'static str,
    stream: TcpStream,
}

impl Connection {
    /// Connects, reads the server's greeting and answers it.
    async fn open(label: &'static str, host: &str, port: u16) -> anyhow::Result<Self> {
        let stream = timeout(Duration::from_secs(5), TcpStream::connect((host, port)))
            .await
            .with_context(|| format!("timed out connecting to {host}:{port}"))?
            .with_context(|| format!("cannot connect to {host}:{port}"))?;
        let mut conn = Self { label, stream };
        println!();
        conn.log(format!("connected to {host}:{port}"));

        let greeting = conn.recv().await.context("no greeting from server")?;
        ensure!(
            greeting.packet_type == account::CONNECTION,
            "expected greeting opcode -1, got {}",
            greeting.packet_type
        );
        let seed = PacketReader::new(greeting.payload).read_i16()?;

        let mut reply = Payload::default();
        reply.i16(seed ^ HANDSHAKE_DEGREE);
        reply.u32(unix_time());
        conn.send(account::CONNECTION_RESPONSE, &reply).await?;
        conn.log(format!("handshake done (seed {seed})"));
        Ok(conn)
    }

    fn log(&self, message: impl AsRef<str>) {
        println!("[{:>9}] {}", self.label, message.as_ref());
    }

    /// Sends one frame: `[u32 length][i16 opcode][payload][u32 length ^ key]`.
    async fn send(&mut self, opcode: i16, payload: &Payload) -> anyhow::Result<()> {
        let length = u32::try_from(payload.0.len() + 10)?;
        let mut frame = Vec::with_capacity(length as usize);
        frame.extend_from_slice(&length.to_le_bytes());
        frame.extend_from_slice(&opcode.to_le_bytes());
        frame.extend_from_slice(&payload.0);
        frame.extend_from_slice(&(length ^ FRAME_CHECKSUM_XOR).to_le_bytes());
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    async fn recv(&mut self) -> anyhow::Result<RawPacket> {
        let mut header = [0_u8; 4];
        self.stream
            .read_exact(&mut header)
            .await
            .context("server closed the connection")?;
        // Same rule the services use: 32-bit length when the high half is
        // zero, otherwise a 16-bit length followed by the opcode.
        let wide = u32::from_le_bytes(header);
        let length = if header[2] == 0 && header[3] == 0 && wide >= 10 {
            wide as usize
        } else {
            usize::from(u16::from_le_bytes([header[0], header[1]]))
        };
        ensure!(
            (MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&length),
            "invalid frame length {length}"
        );
        let mut frame = vec![0_u8; length];
        frame[..4].copy_from_slice(&header);
        self.stream.read_exact(&mut frame[4..]).await?;
        Ok(PacketReader::from_frame(&frame)?)
    }

    /// Reads until one of `opcodes` arrives, noting anything else on the way.
    async fn expect(&mut self, opcodes: &[i16]) -> anyhow::Result<RawPacket> {
        loop {
            let packet = timeout(Duration::from_secs(10), self.recv())
                .await
                .with_context(|| format!("no reply with opcode {opcodes:?} within 10s"))??;
            if opcodes.contains(&packet.packet_type) {
                return Ok(packet);
            }
            self.log(format!(
                "(skipping opcode {} while waiting for {opcodes:?})",
                packet.packet_type
            ));
        }
    }
}

fn unix_time() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}
