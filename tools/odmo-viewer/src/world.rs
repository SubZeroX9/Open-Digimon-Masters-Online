//! What the viewer knows about the map, rebuilt from game packets.

use std::collections::{BTreeMap, VecDeque};

use odmo_protocol::{PacketReader, ProtocolError};
use serde_json::{Value, json};

const KIND_DIGIMON: u16 = 1;
const KIND_TAMER: u16 = 2;
const KIND_ITEM: u16 = 3;
const KIND_MONSTER: u16 = 4;

const SYNC_NEW: u8 = 1;
const SYNC_IN: u8 = 3;
const SYNC_OUT: u8 = 4;
const SYNC_TAMER_WALK: u8 = 5;
const SYNC_DIGIMON_WALK: u8 = 6;

const TAMER_VISUAL_BYTES: usize = 17 * 69;
const DIGIMON_EXTEND_STATS: usize = 7;
const SEED_RECORD_BYTES: usize = 16;
const LOG_LINES: usize = 60;
/// Initial information: equipment (16), then 12 + 1 + 5 more item records.
const INITIAL_INFO_ITEM_RECORDS: usize = 16 + 12 + 1 + 5;
const ITEM_RECORD_BYTES: usize = 69;
const QUEST_SNAPSHOT_BYTES: usize = 1_432;

#[derive(Debug, Clone)]
pub struct Me {
    pub handle: u32,
    pub name: String,
    pub model: i32,
    pub level: i16,
    pub x: i32,
    pub y: i32,
    /// Movement speed from the initial information, in map units per second.
    pub speed: i32,
    pub partner_handle: u32,
    pub partner_name: String,
    pub partner_type: i32,
    pub partner_x: i32,
    pub partner_y: i32,
}

#[derive(Debug, Clone)]
struct Entity {
    kind: u16,
    type_id: u32,
    x: i32,
    y: i32,
    name: String,
    level: u8,
    hp_rate: u8,
}

#[derive(Debug)]
pub struct World {
    pub map_id: i32,
    pub bounds: Option<(i32, i32)>,
    pub me: Me,
    pub target: Option<(i32, i32)>,
    pub connected: bool,
    entities: BTreeMap<u32, Entity>,
    opcode_counts: BTreeMap<i16, u64>,
    log: VecDeque<String>,
}

impl World {
    pub fn new(map_id: i32, bounds: Option<(i32, i32)>, me: Me) -> Self {
        Self {
            map_id,
            bounds,
            me,
            target: None,
            connected: true,
            entities: BTreeMap::new(),
            opcode_counts: BTreeMap::new(),
            log: VecDeque::new(),
        }
    }

    pub fn note(&mut self, line: impl Into<String>) {
        let line = line.into();
        println!("[   viewer] {line}");
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    /// Feeds one server packet into the model.
    pub fn apply(&mut self, opcode: i16, payload: Vec<u8>) {
        *self.opcode_counts.entry(opcode).or_default() += 1;
        if opcode != odmo_protocol::opcode::game::MAP_ENTITY {
            return;
        }
        if let Err(error) = self.apply_sync(payload) {
            self.note(format!("could not fully read an entity packet: {error}"));
        }
    }

    fn apply_sync(&mut self, payload: Vec<u8>) -> Result<(), ProtocolError> {
        let mut reader = PacketReader::new(payload);
        let action = reader.read_u8()?;
        match action {
            SYNC_NEW | SYNC_IN => {
                let count = reader.read_u16()?;
                for _ in 0..count {
                    let (packed, entity) = read_entity(&mut reader)?;
                    if packed == self.my_packed_handle()
                        || packed == self.my_partner_packed_handle()
                    {
                        continue;
                    }
                    self.note(format!(
                        "{} {} appeared at ({}, {})",
                        kind_label(entity.kind),
                        describe(&entity),
                        entity.x,
                        entity.y
                    ));
                    self.entities.insert(packed, entity);
                }
            }
            SYNC_OUT => {
                let count = reader.read_i16()?;
                for _ in 0..count.max(0) {
                    let handle = reader.read_u32()?;
                    let _x = reader.read_i32()?;
                    let _y = reader.read_i32()?;
                    self.remove(handle);
                }
            }
            SYNC_TAMER_WALK | SYNC_DIGIMON_WALK => {
                let count = reader.read_i16()?;
                for _ in 0..count.max(0) {
                    let packed = reader.read_u32()?;
                    let x = reader.read_i32()?;
                    let y = reader.read_i32()?;
                    let _flag = reader.read_u8()?;
                    if packed == self.my_packed_handle() {
                        self.me.x = x;
                        self.me.y = y;
                    } else if packed == self.my_partner_packed_handle() {
                        self.me.partner_x = x;
                        self.me.partner_y = y;
                    } else if let Some(entity) = self.entities.get_mut(&packed) {
                        entity.x = x;
                        entity.y = y;
                    } else {
                        // Someone the server never introduced with a load
                        // packet: show it anyway, with what the walk tells us.
                        let entity = Entity {
                            kind: (packed >> 16) as u16,
                            type_id: packed & 0xFFFF,
                            x,
                            y,
                            name: String::new(),
                            level: 0,
                            hp_rate: 255,
                        };
                        self.note(format!(
                            "{} #{} walked into view without being loaded first",
                            kind_label(entity.kind),
                            entity.type_id
                        ));
                        self.entities.insert(packed, entity);
                    }
                }
            }
            // Buffs, chat and the other sub-packets that share opcode 1006
            // do not change what the map shows.
            _ => {}
        }
        Ok(())
    }

    /// Unload packets carry either a packed `kind << 16 | handle` or a bare
    /// handle; a bare one matches any kind.
    fn remove(&mut self, handle: u32) {
        let removed: Vec<u32> = if handle >> 16 != 0 {
            vec![handle]
        } else {
            self.entities
                .keys()
                .copied()
                .filter(|packed| packed & 0xFFFF == handle)
                .collect()
        };
        for packed in removed {
            if let Some(entity) = self.entities.remove(&packed) {
                let line = format!(
                    "{} {} left view",
                    kind_label(entity.kind),
                    describe(&entity)
                );
                self.note(line);
            }
        }
    }

    fn my_packed_handle(&self) -> u32 {
        if self.me.handle >> 16 != 0 {
            self.me.handle
        } else {
            (u32::from(KIND_TAMER) << 16) | (self.me.handle & 0xFFFF)
        }
    }

    fn my_partner_packed_handle(&self) -> u32 {
        if self.me.partner_handle >> 16 != 0 {
            self.me.partner_handle
        } else {
            (u32::from(KIND_DIGIMON) << 16) | (self.me.partner_handle & 0xFFFF)
        }
    }

    pub fn snapshot(&self) -> Value {
        let entities: Vec<Value> = self
            .entities
            .iter()
            .map(|(packed, entity)| {
                json!({
                    "id": packed,
                    "kind": kind_label(entity.kind),
                    "type": entity.type_id,
                    "x": entity.x,
                    "y": entity.y,
                    "name": entity.name,
                    "level": entity.level,
                    "hp": entity.hp_rate,
                })
            })
            .collect();
        let opcodes: Vec<Value> = self
            .opcode_counts
            .iter()
            .map(|(opcode, count)| json!([opcode, count]))
            .collect();
        json!({
            "connected": self.connected,
            "map": {
                "id": self.map_id,
                "width": self.bounds.map(|b| b.0),
                "height": self.bounds.map(|b| b.1),
            },
            "me": {
                "name": self.me.name,
                "model": self.me.model,
                "level": self.me.level,
                "x": self.me.x,
                "y": self.me.y,
                "speed": self.me.speed,
                "partner": {
                    "name": self.me.partner_name,
                    "type": self.me.partner_type,
                    "x": self.me.partner_x,
                    "y": self.me.partner_y,
                },
            },
            "target": self.target.map(|(x, y)| json!({"x": x, "y": y})),
            "entities": entities,
            "opcodes": opcodes,
            "log": self.log,
        })
    }
}

/// Reads one typed entry of a 1006 load block: a 16-byte header, then a
/// body whose layout depends on the entity kind.
fn read_entity(reader: &mut PacketReader) -> Result<(u32, Entity), ProtocolError> {
    let previous_x = reader.read_i32()?;
    let previous_y = reader.read_i32()?;
    let packed = reader.read_u32()?;
    let type_id = reader.read_u32()?;
    let kind = (packed >> 16) as u16;
    let mut entity = Entity {
        kind,
        type_id,
        x: 0,
        y: 0,
        name: String::new(),
        level: 0,
        hp_rate: 255,
    };

    match kind {
        KIND_MONSTER => {
            entity.x = reader.read_i32()?;
            entity.y = reader.read_i32()?;
            entity.hp_rate = reader.read_u8()?;
            entity.level = reader.read_u8()?;
            let _growth_skill = reader.read_u32()?;
            let _growth_stack = reader.read_u32()?;
            let _condition = reader.read_u32()?;
            let seeds = reader.read_u32()? as usize;
            reader.read_bytes(seeds * SEED_RECORD_BYTES)?;
        }
        KIND_TAMER => {
            entity.x = reader.read_i32()?;
            entity.y = reader.read_i32()?;
            entity.name = read_entity_string(reader)?;
            entity.level = reader.read_u8()?;
            let _facing = reader.read_f32()?;
            let _speed = reader.read_u16()?;
            entity.hp_rate = reader.read_u8()?;
            reader.read_bytes(TAMER_VISUAL_BYTES)?;
            let condition = reader.read_u32()?;
            let _reserved = reader.read_u32()?;
            let _partner = reader.read_u32()?;
            let _size = reader.read_u16()?;
            let _guild = reader.read_u8()?;
            let _achievement = reader.read_u16()?;
            let _team = reader.read_u8()?;
            let _seal = reader.read_u16()?;
            if condition & 0x4 != 0 {
                let _shop = read_entity_string(reader)?;
            }
            let _costume = reader.read_u32()?;
        }
        KIND_DIGIMON => {
            entity.x = reader.read_i32()?;
            entity.y = reader.read_i32()?;
            entity.name = read_entity_string(reader)?;
            let _size = reader.read_u16()?;
            entity.level = reader.read_u8()?;
            let _facing = reader.read_f32()?;
            let _move_speed = reader.read_u16()?;
            let _attack_speed = reader.read_u16()?;
            let _spawn = reader.read_u8()?;
            let _owner = reader.read_u32()?;
            entity.hp_rate = reader.read_u8()?;
            let _condition = reader.read_u32()?;
            reader.read_bytes(2 + DIGIMON_EXTEND_STATS * 2)?;
            let _appearance = reader.read_u32()?;
        }
        KIND_ITEM => {
            entity.x = previous_x;
            entity.y = previous_y;
            let _owner = reader.read_u32()?;
            let _flags = reader.read_u8()?;
        }
        _ => {
            entity.x = previous_x;
            entity.y = previous_y;
        }
    }
    Ok((packed, entity))
}

/// 1006 entity strings are `[u16 length][bytes]` with no terminator.
fn read_entity_string(reader: &mut PacketReader) -> Result<String, ProtocolError> {
    let len = usize::from(reader.read_u16()?);
    let bytes = reader.read_bytes(len)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn kind_label(kind: u16) -> &'static str {
    match kind {
        KIND_DIGIMON => "digimon",
        KIND_TAMER => "tamer",
        KIND_ITEM => "item",
        KIND_MONSTER => "monster",
        _ => "entity",
    }
}

fn describe(entity: &Entity) -> String {
    if entity.name.is_empty() {
        format!("#{}", entity.type_id)
    } else {
        format!("'{}'", entity.name)
    }
}

/// Parses the head of the 1003 initial-information packet.
pub fn parse_initial_info(payload: Vec<u8>) -> Result<Me, ProtocolError> {
    let mut reader = PacketReader::new(payload);
    let _version = reader.read_i32()?;
    let _flag = reader.read_u8()?;
    let x = reader.read_i32()?;
    let y = reader.read_i32()?;
    let handle = reader.read_u32()?;
    let model = reader.read_i32()?;
    let name = reader.read_modern_utf8_string()?;
    let _experience = reader.read_u64()?;
    let level = reader.read_i16()?;
    for _ in 0..7 {
        // hp, ds, current hp, current ds, fatigue, at, de; ms comes next.
        let _ = reader.read_i32()?;
    }
    let speed = reader.read_i32()?;
    reader.read_bytes(INITIAL_INFO_ITEM_RECORDS * ITEM_RECORD_BYTES + QUEST_SNAPSHOT_BYTES)?;
    let _unused = reader.read_u16()?;
    let _digimon_slots = reader.read_u8()?;
    let partner_handle = reader.read_u32()?;
    let partner_type = reader.read_i32()?;
    let partner_name = reader.read_modern_utf8_string()?;
    Ok(Me {
        handle,
        name,
        model,
        level,
        x,
        y,
        speed,
        partner_handle,
        partner_name,
        partner_type,
        // The partner starts next to the tamer; its walks move it from there.
        partner_x: x,
        partner_y: y,
    })
}
