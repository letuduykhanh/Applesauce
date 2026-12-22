/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Read-only battle trace for Autumn Dynasty (`com.bulkypix.autumnwar*`).
//!
//! About ten times a second it walks the game's player and unit lists in guest
//! memory and logs one `[ABT]` line whenever any unit changed. This lets a
//! balance test be judged from the log instead of from a player's description.
//! It never writes to guest memory. Layout offsets come from the decompiled
//! `World::FindNearestEnemy`, `Unit::Update`, `Unit::Fight` and
//! `Unit::TakeDamage` of the 1.5 binary; any other binary is skipped by the
//! check on the world pointer and the sanity limits below.

use crate::fs::Fs;
use crate::mem::{Mem, Ptr};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `TDSingleton<World>::instance_`.
const WORLD_SINGLETON: u32 = 0x7f06d8;
/// `Global::Difficulty` (int) and `Global::IsMultiplayer` (bool).
const DIFFICULTY: u32 = 0x823078;
const IS_MULTIPLAYER: u32 = 0x823074;
const SAMPLE_EVERY: Duration = Duration::from_millis(100);
const MAX_PLAYERS: u32 = 8;
const MAX_UNITS_PER_PLAYER: u32 = 300;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Set for the Balance Lab test build only; cleared once the save is seeded.
static SEED_PENDING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

struct State {
    start: Instant,
    last_sample: Instant,
    last_line: String,
    announced_start: bool,
    announced_end: bool,
}

pub fn init(bundle_identifier: &str) {
    let on = bundle_identifier.starts_with("com.bulkypix.autumnwar");
    ENABLED.store(on, Relaxed);
    SEED_PENDING.store(bundle_identifier.ends_with(".balancelab"), Relaxed);
    *STATE.lock().unwrap() = None;
    if on {
        log!("Battle trace enabled for {}: lines start with [ABT].", bundle_identifier);
    }
}

/// Save keys the game checks before it opens Skirmish (`levelunlocked >= 3`)
/// and before it lets a map be picked (`skirmishunlockprogress`).
const UNLOCK_KEYS: [(&str, &str); 2] = [("levelunlocked", "3"), ("skirmishunlockprogress", "99")];

/// Balance Lab only: make Skirmish and every map selectable without playing
/// the campaign, by writing the two unlock keys into the game's
/// `Documents/playerdata.txt` (`key=value` lines) once per launch.
pub fn seed_unlocks(fs: &mut Fs) {
    if !SEED_PENDING.swap(false, Relaxed) {
        return;
    }
    let docs = fs.home_directory().join("Documents");
    let file = docs.join("playerdata.txt");
    if fs.create_dir_all(&docs).is_err() {
        log!("[ABT] could not create {}", docs.as_str());
        return;
    }
    let existing = fs
        .read(&file)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let mut text: String = existing
        .lines()
        .filter(|l| !UNLOCK_KEYS.iter().any(|(k, _)| l.trim_start().starts_with(k)))
        .map(|l| format!("{l}\n"))
        .collect();
    for (key, value) in UNLOCK_KEYS {
        text.push_str(&format!("{key}={value}\n"));
    }
    match fs.write(&file, text.as_bytes()) {
        Ok(()) => log!("[ABT] seeded skirmish unlock keys in {}", file.as_str()),
        Err(()) => log!("[ABT] could not write {}", file.as_str()),
    }
}

/// Skip the null page and address wraparound; `Mem` handles the rest.
fn in_guest(addr: u32, len: u32) -> bool {
    addr >= 0x1000 && addr.checked_add(len).is_some()
}

fn read_u32(mem: &Mem, addr: u32) -> Option<u32> {
    if addr % 4 != 0 || !in_guest(addr, 4) {
        return None;
    }
    Some(mem.read(Ptr::<u32, false>::from_bits(addr)))
}

fn read_f32(mem: &Mem, addr: u32) -> Option<f32> {
    read_u32(mem, addr).map(f32::from_bits)
}

fn read_u8(mem: &Mem, addr: u32) -> Option<u8> {
    if !in_guest(addr, 1) {
        return None;
    }
    Some(mem.read(Ptr::<u8, false>::from_bits(addr)))
}

pub fn sample(mem: &Mem) {
    if !ENABLED.load(Relaxed) {
        return;
    }
    let now = Instant::now();
    let mut guard = STATE.lock().unwrap();
    let st = guard.get_or_insert_with(|| State {
        start: now,
        last_sample: now - SAMPLE_EVERY,
        last_line: String::new(),
        announced_start: false,
        announced_end: false,
    });
    if now.duration_since(st.last_sample) < SAMPLE_EVERY {
        return;
    }
    st.last_sample = now;

    let Some(world) = read_u32(mem, WORLD_SINGLETON).filter(|&w| w != 0) else {
        return;
    };
    let (Some(begin), Some(end)) = (read_u32(mem, world + 0x54), read_u32(mem, world + 0x58)) else {
        return;
    };
    if end < begin || (end - begin) / 4 > MAX_PLAYERS {
        return;
    }

    let mut line = String::new();
    let mut seen: Vec<u32> = Vec::new();
    let mut fighters = [0u32; MAX_PLAYERS as usize];
    for p in 0..(end - begin) / 4 {
        let Some(player) = read_u32(mem, begin + p * 4).filter(|&v| v != 0) else {
            continue;
        };
        // Gold and acumen are stored scrambled: `Player::GetSilver` is
        // `raw/2 - 13` and `Player::GetAcumen` is `raw/5 - 11`.
        if let (Some(silver), Some(acumen)) = (read_u32(mem, player), read_u32(mem, player + 8)) {
            line.push_str(&format!(
                " $P{p}:{}g/{}a",
                (silver as i32) / 2 - 13,
                (acumen as i32) / 5 - 11
            ));
        }
        let sentinel = player + 0x34;
        let Some(mut node) = read_u32(mem, sentinel) else {
            continue;
        };
        let mut count = 0;
        while node != sentinel && count < MAX_UNITS_PER_PLAYER {
            count += 1;
            let Some(unit) = read_u32(mem, node + 8).filter(|&u| u != 0) else {
                break;
            };
            // The player list can hold the same unit under two players, and a
            // freed node reads as garbage; keep each live unit once.
            let genre = read_u32(mem, unit + 0x70).unwrap_or(99);
            let max = read_u32(mem, unit + 0x7c).unwrap_or(0) as i32;
            let valid = read_u8(mem, unit + 0xe).is_some_and(|b| b & 1 != 0)
                && genre <= 8
                && (1..=100_000).contains(&max)
                && !seen.contains(&unit);
            if valid {
                seen.push(unit);
                let building = read_u8(mem, unit + 0x174).is_some_and(|b| b & 1 != 0);
                let life = read_u32(mem, unit + 0x78).unwrap_or(0) as i32;
                let x = read_f32(mem, unit + 0x94).unwrap_or(0.0);
                let z = read_f32(mem, unit + 0x9c).unwrap_or(0.0);
                let cd = read_u32(mem, unit + 0x124).unwrap_or(0) as i32;
                let vol = read_u32(mem, unit + 0x12c).unwrap_or(0) as i32;
                let lock = read_u32(mem, unit + 0x130).unwrap_or(0) as i32;
                if !building && life > 0 && (p as usize) < fighters.len() {
                    fighters[p as usize] += 1;
                }
                line.push_str(&format!(
                    " P{p}{}{genre}#{:x}:{life}/{max}@{:.0},{:.0}k{cd}/{vol}/{lock}",
                    if building { "B" } else { "U" },
                    (unit >> 4) & 0xfff,
                    x,
                    z
                ));
            }
            let Some(next) = read_u32(mem, node) else {
                break;
            };
            node = next;
        }
    }
    if line.is_empty() {
        return;
    }

    let t = now.duration_since(st.start).as_secs_f32();
    if !st.announced_start {
        st.announced_start = true;
        let difficulty = read_u32(mem, DIFFICULTY).map(|d| d as i32);
        let multiplayer = read_u8(mem, IS_MULTIPLAYER).map(|b| b & 1);
        log!("[ABT] difficulty={:?} multiplayer={:?}", difficulty, multiplayer);
        log!("[ABT] BEGIN t={:.1}s legend: $P<player>:<gold>g/<acumen>a  P<player><U|B><genre 0=Sword 1=Spear 2=Archer 3=Horse 4=Catapult>#<unit id>:life/max@x,z k cooldown/volley/lock", t);
    }
    if line != st.last_line {
        log!("[ABT] t={:.1}{}", t, line);
        st.last_line = line;
    }
    let alive_players = fighters.iter().filter(|&&n| n > 0).count();
    if !st.announced_end && alive_players == 1 && fighters[0] + fighters[1] > 0 {
        st.announced_end = true;
        log!(
            "[ABT] END t={:.1}s fighting groups left: P0={} P1={}",
            t,
            fighters[0],
            fighters[1]
        );
    }
}
