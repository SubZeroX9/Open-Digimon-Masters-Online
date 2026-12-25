//! Client-side plumbing shared by `odmo-test-client` and `odmo-viewer`:
//! frame encoding, the server handshake, and the account and character
//! steps that end in a game-server redirect.

use std::time::Duration;

use anyhow::{Context, bail, ensure};
use odmo_protocol::opcode::{account, character};
use odmo_protocol::{PacketReader, RawPacket};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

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

/// What the account and character steps need to know.
#[derive(Debug, Clone)]
pub struct LoginOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub pin: Option<String>,
    pub server_id: i32,
    pub slot: Option<u32>,
    pub create: Option<String>,
    pub partner_name: String,
    /// Connect here instead of the character host the server advertises.
    pub character_host: Option<String>,
    /// Label sent as the "cpu" login field, so server logs show which tool logged in.
    pub client_label: String,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7029,
            user: "ODMO".to_string(),
            password: "123456".to_string(),
            pin: None,
            server_id: 1,
            slot: None,
            create: None,
            partner_name: "Partner".to_string(),
            character_host: None,
            client_label: "odmo-test-client".to_string(),
        }
    }
}

impl LoginOptions {
    /// Applies one of the shared login flags. Returns `false` when `flag` is
    /// not a login flag, so the caller can try its own.
    pub fn apply_flag(&mut self, flag: &str, value: String) -> anyhow::Result<bool> {
        match flag {
            "--host" => self.host = value,
            "--port" => self.port = value.parse().context("--port")?,
            "--user" => self.user = value,
            "--password" => self.password = value,
            "--pin" => self.pin = Some(value),
            "--server" => self.server_id = value.parse().context("--server")?,
            "--slot" => self.slot = Some(value.parse().context("--slot")?),
            "--create" => self.create = Some(value),
            "--partner-name" => self.partner_name = value,
            "--character-host" => self.character_host = Some(value),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Credentials the account service hands out for the next hops.
#[derive(Debug, Clone)]
pub struct TransferTicket {
    pub account_id: u32,
    pub access_code: u32,
    pub character_host: String,
    pub character_port: u16,
}

#[derive(Debug, Clone)]
pub struct GameTarget {
    pub host: String,
    pub port: u16,
    pub map_id: i32,
    pub character_name: String,
}

pub async fn account_step(options: &LoginOptions) -> anyhow::Result<TransferTicket> {
    let mut conn = Connection::open("account", &options.host, options.port).await?;

    let mut login = Payload::default();
    login.u32(0); // net version
    login.modern_str(""); // user type
    login.modern_str(&options.user);
    login.modern_str(&options.password);
    login.modern_str(&options.client_label); // cpu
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

pub async fn character_step(
    options: &LoginOptions,
    ticket: &TransferTicket,
) -> anyhow::Result<GameTarget> {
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

    Ok(GameTarget {
        host,
        port,
        map_id,
        character_name: selected.name.clone(),
    })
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

/// `[xor u32][account id u32][access code u32]`, used by both the character
/// and game services to admit the client.
pub fn access_payload(ticket: &TransferTicket) -> Payload {
    let mut payload = Payload::default();
    payload.u32(0);
    payload.u32(ticket.account_id);
    payload.u32(ticket.access_code);
    payload
}

/// Little-endian payload builder.
#[derive(Default)]
pub struct Payload(Vec<u8>);

impl Payload {
    pub fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    pub fn i16(&mut self, value: i16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    pub fn i32(&mut self, value: i32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    pub fn f32(&mut self, value: f32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    /// `[u16 byte length][UTF-8 bytes]`.
    pub fn modern_str(&mut self, value: &str) {
        let len = u16::try_from(value.len()).unwrap_or(u16::MAX);
        self.0.extend_from_slice(&len.to_le_bytes());
        self.0
            .extend_from_slice(&value.as_bytes()[..usize::from(len)]);
    }
    /// Fixed-width UTF-16LE field, zero padded.
    pub fn fixed_utf16(&mut self, value: &str, code_units: usize) {
        let mut units: Vec<u16> = value.encode_utf16().take(code_units - 1).collect();
        units.resize(code_units, 0);
        for unit in units {
            self.0.extend_from_slice(&unit.to_le_bytes());
        }
    }
}

/// Writes one frame: `[u32 length][i16 opcode][payload][u32 length ^ key]`.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: i16,
    payload: &Payload,
) -> anyhow::Result<()> {
    let length = u32::try_from(payload.0.len() + 10)?;
    let mut frame = Vec::with_capacity(length as usize);
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&payload.0);
    frame.extend_from_slice(&(length ^ FRAME_CHECKSUM_XOR).to_le_bytes());
    writer.write_all(&frame).await?;
    Ok(())
}

/// Reads one frame in either the modern 32-bit or the legacy 16-bit layout.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> anyhow::Result<RawPacket> {
    let mut header = [0_u8; 4];
    reader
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
    reader.read_exact(&mut frame[4..]).await?;
    Ok(PacketReader::from_frame(&frame)?)
}

/// One connection to an ODMO service, after the greeting exchange.
pub struct Connection {
    label: &'static str,
    stream: TcpStream,
}

impl Connection {
    /// Connects, reads the server's greeting and answers it.
    pub async fn open(label: &'static str, host: &str, port: u16) -> anyhow::Result<Self> {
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

    pub fn log(&self, message: impl AsRef<str>) {
        println!("[{:>9}] {}", self.label, message.as_ref());
    }

    pub async fn send(&mut self, opcode: i16, payload: &Payload) -> anyhow::Result<()> {
        write_frame(&mut self.stream, opcode, payload).await
    }

    pub async fn recv(&mut self) -> anyhow::Result<RawPacket> {
        read_frame(&mut self.stream).await
    }

    /// Reads until one of `opcodes` arrives, noting anything else on the way.
    pub async fn expect(&mut self, opcodes: &[i16]) -> anyhow::Result<RawPacket> {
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

    /// Splits the connection so one task can read while another writes.
    pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
        self.stream.into_split()
    }
}

fn unix_time() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}
