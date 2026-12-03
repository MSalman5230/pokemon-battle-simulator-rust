use pokemon_battle_simulator::{adapter::Game, rng::Seed};
use serde_json::{Value, json, to_value};

fn game(training: bool, max_turns: u32) -> Game {
    let corpus: Value =
        serde_json::from_str(include_str!("../benchmarks/verified-bss-corpus.json")).unwrap();
    let teams = [0, 1].map(|i| corpus["teams"][i]["team"].as_array().unwrap().clone());
    Game::new_prevalidated(teams, Seed::Gen5([1, 2, 3, 4]), max_turns, training).unwrap()
}

#[test]
fn preview_permutations_and_private_critic_contract() {
    let public_game = game(false, 5);
    let normal = to_value(public_game.result()).unwrap();
    assert!(normal.get("training").is_none());
    for view in normal["views"].as_array().unwrap() {
        assert_eq!(view["turn"], 0);
        assert_eq!(view["phase"], "preview");
        let legal = view["legal"].as_array().unwrap();
        assert_eq!(legal.len(), 120);
        assert_eq!(
            legal[0],
            json!({
                "choice": "team 1,2,3", "id": 14, "picks": [0, 1, 2], "kind": "preview",
            })
        );
        assert_eq!(
            legal[119],
            json!({
                "choice": "team 6,5,4", "id": 133, "picks": [5, 4, 3], "kind": "preview",
            })
        );
        assert!(
            view["opponent"].as_array().unwrap().iter().all(|m| {
                m["item"].is_null() && m["ability"].is_null() && m.get("set").is_none()
            })
        );
    }
    let training_game = game(true, 5);
    let training = to_value(training_game.result()).unwrap();
    assert_eq!(normal["views"], training["views"]);
    for i in 0..2 {
        assert_eq!(
            training["training"]["critic_views"][i]["opponent"],
            training["views"][1 - i]["own"]
        );
    }
}

#[test]
fn invalid_joint_choice_does_not_advance_and_turn_cap_keeps_native_phase() {
    let mut game = game(false, 0);
    let before = to_value(game.result()).unwrap();
    assert!(game.step([Some(14), Some(134)]).is_err());
    assert_eq!(to_value(game.result()).unwrap(), before);
    game.step([Some(14), Some(14)]).unwrap();
    let capped = to_value(game.result()).unwrap();
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["ended"], false);
    assert_eq!(capped["views"][0]["turn"], 1);
    assert_eq!(capped["views"][0]["phase"], "move");
    assert_eq!(capped["views"][0]["legal"], json!([]));
    assert!(capped["views"][0]["opponent"][0].get("nickname").is_none());
    assert!(
        capped["views"][0]["opponent"][0]
            .get("current_hp")
            .is_none()
    );
}

#[test]
fn optimized_json_matches_the_regular_result_through_battle_transitions() {
    for training in [false, true] {
        let mut game = game(training, 30);
        let mut action_index = 0;
        loop {
            let result = game.result();
            let regular = serde_json::to_vec(&result).unwrap();
            let mut optimized = Vec::new();
            result.write_json(&mut optimized, false).unwrap();
            assert_eq!(regular, optimized);

            let mut compact = Vec::new();
            result.write_json(&mut compact, true).unwrap();
            if !training {
                assert_eq!(regular, compact);
            }
            let expected: Value = serde_json::from_slice(&regular).unwrap();
            let reduced: Value = serde_json::from_slice(&compact).unwrap();
            if training {
                assert_eq!(reduced["training"]["critic_views"], "shared-rosters-v1");
                for side in 0..2 {
                    assert_eq!(
                        reduced["views"][side]["own"],
                        expected["views"][side]["own"]
                    );
                    for (mon, original) in reduced["views"][side]["opponent"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .zip(expected["views"][side]["opponent"].as_array().unwrap())
                    {
                        if mon.is_array() {
                            assert_eq!(mon[0], original["base_species"]);
                            assert_eq!(mon[1], original["types"]);
                            assert_eq!(original["seen"], false);
                            assert!(original["item"].is_null() && original["ability"].is_null());
                        } else {
                            assert_eq!(mon, original);
                        }
                    }
                }
            }
            if expected["ended"] == true || expected["truncated"] == true {
                break;
            }
            let actions = [0, 1].map(|side| {
                let legal = expected["views"][side]["legal"].as_array().unwrap();
                (!legal.is_empty())
                    .then(|| legal[action_index % legal.len()]["id"].as_u64().unwrap() as usize)
            });
            game.step(actions).unwrap();
            action_index += 1;
        }
    }
}

#[test]
fn revival_legal_actions_use_original_roster_slot_and_exclude_living_bench() {
    let mut game = Game::new_prevalidated(
        [
            vec![
                // Even maximum HP puts the revived public health exactly at
                // the colored 50% boundary.
                json!({"species":"Electrode","moves":["Explosion"],"evs":{"hp":1}}),
                json!({"species":"Pawmot","moves":["Revival Blessing","Tackle"]}),
                json!({"species":"Vaporeon","moves":["Recover"]}),
                json!({"species":"Umbreon","moves":["Recover"]}),
                json!({"species":"Glaceon","moves":["Recover"]}),
                json!({"species":"Espeon","moves":["Recover"]}),
            ],
            [
                "Gengar", "Banette", "Sableye", "Vaporeon", "Scizor", "Umbreon",
            ]
            .into_iter()
            .map(|species| json!({"species":species,"moves":["Recover"]}))
            .collect(),
        ],
        Seed::Gen5([1, 2, 3, 4]),
        8,
        true,
    )
    .unwrap();
    for choices in [
        [Some(14), Some(14)],
        [Some(0), Some(0)],
        [Some(9), None],
        [Some(0), Some(0)],
    ] {
        game.step(choices).unwrap();
    }
    let snapshot = to_value(game.result()).unwrap();
    assert_eq!(snapshot["views"][0]["phase"], "switch");
    let mut delta = pokemon_battle_simulator::adapter::ObservationDelta::default();
    let mut bytes = Vec::new();
    delta
        .write_packed_json(&mut bytes, "battle", &game.result())
        .unwrap();
    let shared: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(shared["$battle_delta_v3"][1], 0);
    assert_eq!(
        snapshot["views"][0]["legal"],
        json!([
            {"id":8,"kind":"switch","slot":0,"party_slot":1,"revive":true,"species":"Electrode","choice":"switch 2"}
        ])
    );
    game.step([Some(8), None]).unwrap();
    let snapshot = to_value(game.result()).unwrap();
    assert_eq!(snapshot["views"][0]["phase"], "move");
    assert_eq!(snapshot["views"][0]["own"][0]["hp"], 0.5);
    assert_eq!(snapshot["views"][0]["own"][0]["fainted"], false);
    assert_eq!(snapshot["views"][1]["opponent"][0]["fainted"], true);
    bytes.clear();
    delta
        .write_packed_json(&mut bytes, "battle", &game.result())
        .unwrap();
    let separated: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(separated["$battle_delta_v2"][1], 0);
    assert!(
        snapshot["views"][0]["legal"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == 8 && row["revive"] == false)
    );
}

/// A minimal reader for `battle-delta-v4`, independent of the encoder.
struct BinaryReader<'a> {
    text: &'a [u8],
    at: usize,
    strings: &'a mut Vec<String>,
}

impl BinaryReader<'_> {
    fn uint(&mut self) -> u64 {
        let mut value = 0;
        loop {
            let byte = self.text[self.at];
            self.at += 1;
            if byte < b']' {
                return value * 32 + u64::from(byte - b'#');
            }
            value = value * 32 + u64::from(byte - b']');
        }
    }

    fn definition(&mut self) -> String {
        let header = self.uint() as usize;
        if header.is_multiple_of(2) {
            let text = &self.text[self.at..self.at + header / 2];
            self.at += header / 2;
            String::from_utf8(text.to_vec()).unwrap()
        } else {
            let units: Vec<u16> = (0..header / 2).map(|_| self.uint() as u16).collect();
            String::from_utf16(&units).unwrap()
        }
    }

    fn value(&mut self) -> Value {
        let byte = self.text[self.at];
        if byte < b'C' || (b']'..b'}').contains(&byte) {
            return json!(self.uint());
        }
        self.at += 1;
        match byte {
            b'N' => Value::Null,
            b'T' => json!(true),
            b'F' => json!(false),
            b'M' => json!(-(self.uint() as i64)),
            b'D' => {
                let high = self.uint();
                let low = self.uint();
                json!(f64::from_bits(high << 32 | low))
            }
            b'L' => serde_json::from_str(&self.definition()).unwrap(),
            b'S' => {
                let id = self.uint() as usize;
                json!(self.strings[id])
            }
            b'[' => {
                let mut items = Vec::new();
                while self.text[self.at] != b'~' {
                    items.push(self.value());
                }
                self.at += 1;
                Value::Array(items)
            }
            b'O' => {
                let mut items = serde_json::Map::new();
                while self.text[self.at] != b'~' {
                    let id = self.uint() as usize;
                    let key = self.strings[id].clone();
                    items.insert(key, self.value());
                }
                self.at += 1;
                Value::Object(items)
            }
            other => panic!("unexpected tag {}", char::from(other)),
        }
    }
}

/// Decode a v4 game entry into the equivalent v2 or v3 JSON delta.
fn binary_as_json(entry: &str, strings: &mut Vec<String>) -> Value {
    let text = entry
        .strip_prefix("$battle_delta_v4:")
        .expect("binary prefix");
    let mut reader = BinaryReader {
        text: text.as_bytes(),
        at: 0,
        strings,
    };
    let key = reader.definition();
    let sequence = reader.uint();
    if sequence == 0 {
        reader.strings.clear();
    }
    let mode = reader.text[reader.at];
    reader.at += 1;
    for _ in 0..reader.uint() {
        let text = reader.definition();
        reader.strings.push(text);
    }
    let Value::Array(body) = reader.value() else {
        panic!("binary body must be an array");
    };
    assert_eq!(reader.at, text.len());
    let mut delta = vec![json!(key), json!(sequence)];
    delta.extend(body);
    let tag = if mode == b'S' {
        "$battle_delta_v3"
    } else {
        "$battle_delta_v2"
    };
    json!({ tag: delta })
}

#[test]
fn binary_deltas_carry_the_same_values_as_packed_json() {
    use pokemon_battle_simulator::adapter::ObservationDelta;
    let mut game = game(true, 40);
    let (mut packed, mut binary) = (ObservationDelta::default(), ObservationDelta::default());
    let mut strings = Vec::new();
    let mut steps = 0;
    loop {
        let result = game.result();
        let mut json_bytes = Vec::new();
        packed
            .write_packed_json(&mut json_bytes, "game", &result)
            .unwrap();
        let mut binary_bytes = Vec::new();
        binary
            .write_binary(&mut binary_bytes, "game", &result)
            .unwrap();
        // Each entry is a JSON string that needs no escaping.
        let entry: String = serde_json::from_slice(&binary_bytes).unwrap();
        assert_eq!(binary_bytes.len(), entry.len() + 2);
        // Compare text, which also checks exact float bits and key order.
        // (Parsing floats with serde_json alone is not correctly rounded.)
        let decoded = serde_json::to_string(&binary_as_json(&entry, &mut strings)).unwrap();
        assert_eq!(decoded.as_bytes(), json_bytes.as_slice(), "step {steps}");
        let views = to_value(&result).unwrap();
        if views["ended"] == true || views["truncated"] == true {
            break;
        }
        let actions = [0, 1].map(|side| {
            let legal = views["views"][side]["legal"].as_array().unwrap();
            (!legal.is_empty()).then(|| {
                legal[(steps * 7 + side) % legal.len()]["id"]
                    .as_u64()
                    .unwrap() as usize
            })
        });
        drop(result);
        game.step(actions).unwrap();
        steps += 1;
    }
    assert!(steps > 5, "the test battle should take several steps");
}
