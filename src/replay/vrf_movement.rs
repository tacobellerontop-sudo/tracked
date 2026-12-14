//! Player movement from a `.vrf` replay file.
//!
//! VALORANT obfuscates the replay's property and RPC payloads, player
//! movement included (see [`super::vrf_spawns`]). The open-source
//! [vrfkit](https://github.com/yakisoba0728/vrfkit) decoder (Apache-2.0)
//! reverses that per game build and decodes the movement RPCs: every
//! character's position and view yaw about 128 times a second. This module
//! keeps a thinned copy of those tracks and puts them on the 2D replay in
//! place of the movement estimated between kills.
//!
//! Characters are tied to players by position: at every kill Riot's match
//! data records where each player stood, and the character whose decoded
//! path passes through those spots is that player. No agent names or
//! account ids from the file are needed, and mirror picks (the same agent on
//! both teams) sort themselves out.

use std::collections::HashMap;
use std::path::Path;

use super::timeline::Sample;
use super::{Loc, MatchReplay};

/// Minimum spacing between kept samples (ms of replay time). The decoded
/// stream is ~128 Hz; 20 Hz with linear interpolation looks the same on a
/// minimap and keeps a 30-minute match to a few MB.
const STEP_MS: u32 = 50;

/// Mean distance (world units, ~cm) between a decoded path and a player's
/// recorded spots above which the two aren't treated as the same person.
const MAX_MATCH_DIST: f32 = 800.0;

/// One thinned movement sample, on the replay file's clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Move {
    pub t_ms: u32,
    pub pos: Loc,
    /// World yaw in radians (the file stores degrees).
    pub yaw: f32,
}

/// Every player character's path through the match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Movement {
    /// Character actor → its path, in time order.
    pub paths: HashMap<u32, Vec<Move>>,
}

/// Decode `path`'s movement. Errors if the file isn't a replay vrfkit can
/// decode (for example a game build newer than the pinned decoder).
pub fn read(path: &Path) -> Result<Movement, String> {
    let mut characters: Vec<u32> = Vec::new();
    let mut raw: HashMap<u32, Vec<Move>> = HashMap::new();
    vrfkit::ReplayReader::new()
        .read_path(path, |ev| {
            if let vrfkit::ReplayEvent::Records(batch) = ev {
                for a in batch.actors {
                    if a.event == "open" && a.archetype_path.as_deref().is_some_and(is_player_character) {
                        characters.push(a.actor_net_guid);
                    }
                }
                for m in batch.movement {
                    if !(m.pos_x.is_finite() && m.pos_y.is_finite() && m.yaw.is_finite()) {
                        continue;
                    }
                    raw.entry(m.character_net_guid).or_default().push(Move {
                        t_ms: m.time_ms,
                        pos: Loc { x: m.pos_x, y: m.pos_y },
                        yaw: m.yaw.to_radians(),
                    });
                }
            }
            Ok::<(), std::convert::Infallible>(())
        })
        .map_err(|e| e.to_string())?;
    let mut paths = HashMap::new();
    for guid in characters {
        if let Some(mut v) = raw.remove(&guid) {
            paths.insert(guid, thin(&mut v));
        }
    }
    Ok(Movement { paths })
}

/// `Default__Clay_PC_C` and the like: a playable character, not its corpse
/// (`*_PostDeath_PC_C`).
fn is_player_character(archetype: &str) -> bool {
    let name = archetype.rsplit(['/', '.']).next().unwrap_or(archetype);
    name.starts_with("Default__") && name.ends_with("_PC_C") && !name.contains("PostDeath")
}

/// Sort by time and keep at most one sample per [`STEP_MS`].
fn thin(v: &mut [Move]) -> Vec<Move> {
    v.sort_by_key(|m| m.t_ms);
    let mut out: Vec<Move> = Vec::with_capacity(v.len() / 4);
    for m in v.iter() {
        if out.last().is_none_or(|l| m.t_ms >= l.t_ms + STEP_MS) {
            out.push(*m);
        }
    }
    out
}

/// Where `path` was at file time `t`, if it has a sample within 500 ms.
fn at(path: &[Move], t: f32) -> Option<Loc> {
    let i = path.partition_point(|m| (m.t_ms as f32) < t);
    [i.checked_sub(1), Some(i)]
        .into_iter()
        .flatten()
        .filter_map(|k| path.get(k))
        .filter(|m| (m.t_ms as f32 - t).abs() <= 500.0)
        .min_by(|a, b| (a.t_ms as f32 - t).abs().total_cmp(&(b.t_ms as f32 - t).abs()))
        .map(|m| m.pos)
}

fn dist(a: Loc, b: Loc) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

/// One round's window on the replay file's clock: `[start, end)` and the
/// file time of round time 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoundClock {
    pub start: u32,
    pub end: u32,
    pub zero: f32,
}

/// Which character is which player: puuid → character actor.
pub fn identify(m: &MatchReplay, clocks: &[RoundClock], mv: &Movement) -> HashMap<String, u32> {
    // (sum of distances, count) per (player, character).
    let mut cost: HashMap<(&str, u32), (f32, u32)> = HashMap::new();
    for (round, clock) in m.rounds.iter().zip(clocks) {
        for tr in &round.timeline.tracks {
            let spots = tr.samples.iter().map(|s| (s.t, s.pos)).chain(tr.death);
            for (t, pos) in spots {
                let ft = clock.zero + t;
                for (guid, path) in &mv.paths {
                    if let Some(p) = at(path, ft) {
                        let c = cost.entry((tr.puuid.as_str(), *guid)).or_default();
                        c.0 += dist(p, pos);
                        c.1 += 1;
                    }
                }
            }
        }
    }
    let mut pairs: Vec<(f32, &str, u32)> = cost
        .into_iter()
        .filter(|(_, (_, n))| *n > 0)
        .map(|((p, g), (sum, n))| (sum / n as f32, p, g))
        .filter(|(d, _, _)| *d <= MAX_MATCH_DIST)
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: HashMap<String, u32> = HashMap::new();
    let mut taken: Vec<u32> = Vec::new();
    for (_, p, g) in pairs {
        if !out.contains_key(p) && !taken.contains(&g) {
            out.insert(p.to_string(), g);
            taken.push(g);
        }
    }
    out
}

/// Replace each identified player's estimated path with the decoded one.
/// Returns how many players got tracked movement.
pub fn attach(m: &mut MatchReplay, clocks: &[RoundClock], mv: &Movement) -> usize {
    let who = identify(m, clocks, mv);
    if who.is_empty() {
        return 0;
    }
    for (round, clock) in m.rounds.iter_mut().zip(clocks) {
        let tl = &mut round.timeline;
        let round_end = clock.end as f32 - clock.zero;
        for tr in &mut tl.tracks {
            let Some(path) = who.get(&tr.puuid).and_then(|g| mv.paths.get(g)) else {
                continue;
            };
            let until = tr.death.map(|(t, _)| t).unwrap_or(round_end);
            let from = path.partition_point(|s| (s.t_ms as f32) < clock.zero.max(clock.start as f32));
            let samples: Vec<Sample> = path[from..]
                .iter()
                .map(|s| Sample {
                    t: s.t_ms as f32 - clock.zero,
                    pos: s.pos,
                    facing: Some(s.yaw),
                })
                .take_while(|s| s.t <= until)
                .collect();
            if !samples.is_empty() {
                tr.samples = samples;
                tr.tracked = true;
            }
        }
        if tl.tracks.iter().any(|t| t.tracked) {
            // Play from the end of the buy phase, as the round plays out.
            tl.start = 0.0;
        }
    }
    m.tracked_movement = true;
    who.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::timeline::{RoundTimeline, Track};
    use crate::replay::RoundReplay;

    fn mv(t: u32, x: f32, y: f32) -> Move {
        Move {
            t_ms: t,
            pos: Loc { x, y },
            yaw: 0.0,
        }
    }

    #[test]
    fn picks_player_characters_only() {
        assert!(is_player_character("Default__Clay_PC_C"));
        assert!(is_player_character("/Game/Characters/Clay/Clay_PC.Default__Clay_PC_C"));
        assert!(!is_player_character("Default__Clay_PostDeath_PC_C"));
        assert!(!is_player_character("Default__GameObject_Smonk_NewSmoke_C"));
    }

    #[test]
    fn thins_to_the_step_in_time_order() {
        let mut v: Vec<Move> = (0..100).rev().map(|i| mv(i * 8, i as f32, 0.0)).collect();
        let out = thin(&mut v);
        assert!(out.windows(2).all(|w| w[1].t_ms >= w[0].t_ms + STEP_MS));
        assert_eq!(out[0].t_ms, 0);
        assert_eq!(out.len(), 792 / 56 + 1);
    }

    /// Two characters with the same agent: each player gets the one whose
    /// path passes through their recorded spots, and their samples move onto
    /// the round clock.
    #[test]
    fn identifies_by_position_and_attaches() {
        let track = |puuid: &str, x: f32, death: Option<(f32, Loc)>| Track {
            puuid: puuid.into(),
            team: "Red".into(),
            agent: "a".into(),
            samples: vec![Sample {
                t: 1000.0,
                pos: Loc { x, y: 0.0 },
                facing: None,
            }],
            death,
            tracked: false,
        };
        let round = RoundReplay {
            num: 0,
            winning_team: "Red".into(),
            result: String::new(),
            attackers: None,
            frames: vec![],
            feed: vec![],
            plant_site: None,
            timeline: RoundTimeline {
                start: 500.0,
                end: 9000.0,
                tracks: vec![
                    track("p1", 100.0, None),
                    track("p2", 5000.0, Some((3000.0, Loc { x: 5000.0, y: 0.0 }))),
                ],
                events: vec![],
            },
            items: vec![],
        };
        let mut m = MatchReplay {
            match_id: String::new(),
            map_id: String::new(),
            queue_id: String::new(),
            game_mode: String::new(),
            started_at_ms: 0,
            players: vec![],
            teams: vec![],
            rounds: vec![round],
            availability: crate::replay::Availability::Available,
            replay_file: None,
            tracked_movement: false,
        };
        // File clock: round starts at 10 s, round time 0 is at 40 s.
        let clocks = [RoundClock {
            start: 10_000,
            end: 60_000,
            zero: 40_000.0,
        }];
        let path = |x: f32| (35_000..50_000).step_by(100).map(|t| mv(t, x, 0.0)).collect::<Vec<_>>();
        let movement = Movement {
            paths: HashMap::from([(7, path(5010.0)), (9, path(90.0))]),
        };
        assert_eq!(attach(&mut m, &clocks, &movement), 2);
        assert!(m.tracked_movement);
        let tl = &m.rounds[0].timeline;
        assert_eq!(tl.start, 0.0);
        let p1 = &tl.tracks[0];
        assert!(p1.tracked);
        assert_eq!(p1.samples[0].pos.x, 90.0);
        assert_eq!(p1.samples[0].t, 0.0);
        // p2's path stops at their death.
        let p2 = &tl.tracks[1];
        assert_eq!(p2.samples[0].pos.x, 5010.0);
        assert!(p2.samples.last().unwrap().t <= 3000.0);
    }

    #[test]
    fn far_paths_are_not_matched() {
        let p = vec![mv(0, 0.0, 0.0), mv(400, 0.0, 0.0)];
        assert_eq!(at(&p, 300.0), Some(Loc { x: 0.0, y: 0.0 }));
        assert_eq!(at(&p, 1000.0), None);
    }
}
