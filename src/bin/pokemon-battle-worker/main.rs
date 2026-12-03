//! Experimental Poke-RL JSON-lines worker.

mod spin;

use pokemon_battle_simulator::{
    adapter::{ActionPlan, FORMAT, Game, ObservationDelta, lookahead, tactics},
    dex::DEX,
    hash::FastBuildHasher,
    rng::Seed,
    validation::TeamValidator,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::{
    borrow::Cow,
    collections::HashMap,
    env, fs,
    io::{self, Write},
    sync::Mutex,
    time::Duration,
};

struct Worker {
    games: HashMap<String, Box<LiveGame>, FastBuildHasher>,
    verified: Option<Value>,
    observations: Observations,
    pool: Option<Pool>,
    stream_steps: bool,
    spin: Duration,
}

enum Pool {
    Rayon(rayon::ThreadPool),
    Spin(spin::Pool),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Observations {
    #[default]
    Full,
    Compact,
    Delta,
    PackedDelta,
    BinaryDelta,
}

struct LiveGame {
    game: Game,
    delta: Option<Box<ObservationDelta>>,
    reply: Vec<u8>,
    plan: Option<ActionPlan>,
}

#[derive(Deserialize)]
struct Batch<'a> {
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    op: &'a str,
    #[serde(borrow)]
    requests: Vec<Step<'a>>,
}

#[derive(Deserialize)]
struct Step<'a> {
    op: &'a str,
    #[serde(borrow)]
    game: Cow<'a, str>,
    actions: [Option<usize>; 2],
}

impl Observations {
    fn delta(self) -> bool {
        matches!(self, Self::Delta | Self::PackedDelta | Self::BinaryDelta)
    }
}

impl Worker {
    fn new() -> Result<Self, String> {
        let mut args = env::args_os().skip(1);
        let mut verified = None;
        let mut observations = Observations::Full;
        let mut pool = None;
        let mut stream_steps = false;
        let mut threads = None;
        let mut spin = None;
        while let Some(option) = args.next() {
            if option == "--compact-observations" && observations == Observations::Full {
                observations = Observations::Compact;
            } else if option == "--delta-observations" && observations == Observations::Full {
                observations = Observations::Delta;
            } else if option == "--packed-delta-observations" && observations == Observations::Full
            {
                observations = Observations::PackedDelta;
            } else if option == "--binary-delta-observations" && observations == Observations::Full
            {
                observations = Observations::BinaryDelta;
            } else if option == "--parallel-steps" && threads.is_none() {
                threads = Some(
                    args.next()
                        .and_then(|s| s.into_string().ok())
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|n| (1..=64).contains(n))
                        .ok_or("--parallel-steps requires a thread count from 1 to 64")?,
                );
            } else if option == "--spin-us" && spin.is_none() {
                spin = Some(Duration::from_micros(
                    args.next()
                        .and_then(|s| s.into_string().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|n| *n <= 1_000_000)
                        .ok_or("--spin-us requires microseconds from 0 to 1000000")?,
                ));
            } else if option == "--stream-steps" && !stream_steps {
                stream_steps = true;
            } else if option == "--verified-teams" && verified.is_none() {
                let path = args.next().ok_or("--verified-teams requires a file")?;
                let data = fs::read(path).map_err(|e| e.to_string())?;
                let manifest: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
                if manifest["revision"] != DEX.revision || manifest["format"] != FORMAT {
                    return Err("verified manifest uses another Showdown revision or format".into());
                }
                if !manifest["teams"].as_array().is_some_and(|rows| {
                    !rows.is_empty()
                        && rows.iter().all(|row| {
                            row["team"].as_array().is_some_and(|t| {
                                t.len() == 6
                                    && t.iter().all(|set| {
                                        set["species"].is_string() && set["moves"].is_array()
                                    })
                            })
                        })
                }) {
                    return Err("invalid verified team manifest".into());
                }
                verified = Some(manifest);
            } else {
                return Err(
                    "usage: pokemon-battle-worker [--verified-teams FILE] [--compact-observations | --delta-observations | --packed-delta-observations | --binary-delta-observations] [--parallel-steps N [--stream-steps] [--spin-us MICROSECONDS]]"
                        .into(),
                );
            }
        }
        if stream_steps && threads.is_none() {
            return Err("--stream-steps requires --parallel-steps".into());
        }
        if let Some(count) = threads {
            pool = Some(if let Some(spin) = spin {
                Pool::Spin(spin::Pool::new(count, spin).map_err(|e| e.to_string())?)
            } else {
                Pool::Rayon(
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(count)
                        .use_current_thread()
                        .build()
                        .map_err(|e| e.to_string())?,
                )
            });
        }
        Ok(Self {
            games: HashMap::default(),
            verified,
            observations,
            pool,
            stream_steps,
            spin: spin.unwrap_or_default(),
        })
    }
}

fn encode(out: &mut Vec<u8>, value: impl Serialize) -> Result<(), String> {
    serde_json::to_writer(out, &value).map_err(|e| e.to_string())
}

impl LiveGame {
    fn step(&mut self, actions: [Option<usize>; 2]) -> Result<(), String> {
        if let Some(plan) = self.plan.take() {
            self.game.step_planned(plan, actions)
        } else {
            self.game.step(actions)
        }
    }

    fn encode(&mut self, out: &mut Vec<u8>, key: &str, mode: Observations) -> Result<(), String> {
        let result = self.game.result();
        self.plan = Some(result.action_plan());
        if let Some(delta) = &mut self.delta {
            if mode == Observations::BinaryDelta {
                delta.write_binary(out, key, &result)
            } else if mode == Observations::PackedDelta {
                delta.write_packed_json(out, key, &result)
            } else {
                delta.write_json(out, key, &result)
            }
        } else {
            result.write_json(out, mode == Observations::Compact)
        }
        .map_err(|e| e.to_string())
    }
}

impl Worker {
    fn parallel_steps(
        &mut self,
        requests: &[Step<'_>],
        id: &str,
        out: &mut Vec<u8>,
    ) -> Option<Result<(), String>> {
        let pool = self.pool.as_ref()?;
        if let [request] = requests {
            if request.op != "step" {
                return None;
            }
            let key = request.game.as_ref();
            let live = self.games.get_mut(key)?;
            if !live.plan.as_ref()?.accepts(request.actions) {
                return None;
            }
            out.push(b'[');
            let result = live
                .step(request.actions)
                .and_then(|()| live.encode(out, key, self.observations));
            out.push(b']');
            return Some(result);
        }
        if requests.is_empty() {
            return None;
        }
        for (index, request) in requests.iter().enumerate() {
            if request.op != "step"
                || requests[..index]
                    .iter()
                    .any(|seen| seen.game == request.game)
                || !self
                    .games
                    .get(request.game.as_ref())
                    .and_then(|live| live.plan.as_ref())
                    .is_some_and(|plan| plan.accepts(request.actions))
            {
                return None;
            }
        }
        let mut jobs: Vec<_> = requests
            .iter()
            .map(|request| {
                (
                    request.game.as_ref(),
                    request.actions,
                    self.games.remove_entry(request.game.as_ref()).unwrap(),
                    None,
                )
            })
            .collect();
        let mode = self.observations;
        let pool = match pool {
            Pool::Spin(pool) => {
                let stream = self.stream_steps;
                // Small rounds let the client start decoding early without a
                // write for every game. The last games go out with the reply.
                const ROUND: usize = 2;
                let jobs: Vec<_> = jobs.into_iter().map(Mutex::new).collect();
                let failed = std::sync::atomic::AtomicBool::new(false);
                // Completed games waiting to be streamed, and the bytes written so far.
                let ready = Mutex::new((Vec::<usize>::new(), 0usize, None::<String>));
                pool.run(jobs.len(), &|index| {
                    let mut job = jobs[index].lock().unwrap();
                    let (key, actions, (_, live), error) = &mut *job;
                    let mut reply = std::mem::take(&mut live.reply);
                    reply.clear();
                    *error = live
                        .step(*actions)
                        .and_then(|()| live.encode(&mut reply, key, mode))
                        .err();
                    live.reply = reply;
                    if error.is_some() {
                        failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    drop(job);
                    if !stream {
                        return;
                    }
                    // Send completed games in rounds. A client decodes each
                    // round while the remaining games are being stepped.
                    let mut state = ready.lock().unwrap();
                    state.0.push(index);
                    state.1 += 1;
                    if state.0.len() < ROUND || state.1 == jobs.len() {
                        return;
                    }
                    if failed.load(std::sync::atomic::Ordering::Relaxed) || state.2.is_some() {
                        state.0.clear();
                        return;
                    }
                    let round = std::mem::take(&mut state.0);
                    // Write without holding the queue, so other workers can
                    // record finished games and claim new ones meanwhile.
                    drop(state);
                    let mut part = Vec::new();
                    for &done in &round {
                        let job = jobs[done].lock().unwrap();
                        part.extend_from_slice(b"{\"id\":");
                        part.extend_from_slice(id.as_bytes());
                        part.extend_from_slice(b",\"part\":[");
                        part.extend_from_slice(done.to_string().as_bytes());
                        part.extend_from_slice(b",[");
                        part.extend_from_slice(&job.2.1.reply);
                        part.extend_from_slice(b"]]}\n");
                    }
                    let mut stdout = io::stdout().lock();
                    if let Err(e) = stdout.write_all(&part).and_then(|()| stdout.flush()) {
                        ready.lock().unwrap().2 = Some(e.to_string());
                        failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
                let (remaining, _, write_error) = ready.into_inner().unwrap();
                if stream
                    && write_error.is_none()
                    && !failed.load(std::sync::atomic::Ordering::Relaxed)
                {
                    // The reply prefix is already in `out`. Put the last parts first.
                    let prefix = std::mem::take(out);
                    for &done in &remaining {
                        let job = jobs[done].lock().unwrap();
                        out.extend_from_slice(b"{\"id\":");
                        out.extend_from_slice(id.as_bytes());
                        out.extend_from_slice(b",\"part\":[");
                        out.extend_from_slice(done.to_string().as_bytes());
                        out.extend_from_slice(b",[");
                        out.extend_from_slice(&job.2.1.reply);
                        out.extend_from_slice(b"]]}\n");
                    }
                    out.extend_from_slice(&prefix);
                }
                let mut first_error = None;
                if !stream {
                    out.push(b'[');
                }
                for (i, job) in jobs.into_iter().enumerate() {
                    let (_, _, (key, live), error) = job.into_inner().unwrap();
                    if !stream {
                        if i != 0 {
                            out.push(b',');
                        }
                        out.extend_from_slice(&live.reply);
                    }
                    self.games.insert(key, live);
                    if first_error.is_none() {
                        first_error = error;
                    }
                }
                if let Some(error) = first_error.or(write_error) {
                    return Some(Err(error));
                }
                if stream {
                    return Some(encode(out, json!({"$battle_stream":requests.len()})));
                }
                out.push(b']');
                return Some(Ok(()));
            }
            Pool::Rayon(pool) => pool,
        };
        let stream = self.stream_steps;
        let group_size = if stream {
            jobs.len().div_ceil(pool.current_num_threads())
        } else {
            1
        };
        let prefix = if stream {
            let mut prefix = b"{\"id\":".to_vec();
            prefix.extend_from_slice(id.as_bytes());
            prefix.extend_from_slice(b",\"part\":[");
            prefix
        } else {
            Vec::new()
        };
        let send = pool.install(|| {
            jobs.par_chunks_mut(group_size)
                .enumerate()
                .try_for_each(|(group, jobs)| {
                    for (key, actions, (_, live), error) in jobs.iter_mut() {
                        let mut reply = std::mem::take(&mut live.reply);
                        reply.clear();
                        *error = live
                            .step(*actions)
                            .and_then(|()| live.encode(&mut reply, key, mode))
                            .err();
                        live.reply = reply;
                    }
                    if !stream || jobs.iter().any(|(_, _, _, error)| error.is_some()) {
                        return Ok(());
                    }
                    let mut part = prefix.clone();
                    encode(&mut part, group * group_size)?;
                    part.extend_from_slice(b",[");
                    for (index, (_, _, (_, live), _)) in jobs.iter().enumerate() {
                        if index != 0 {
                            part.push(b',');
                        }
                        part.extend_from_slice(&live.reply);
                    }
                    part.extend_from_slice(b"]]}\n");
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(&part).map_err(|e| e.to_string())?;
                    stdout.flush().map_err(|e| e.to_string())
                })
        });
        if !stream {
            out.push(b'[');
        }
        let mut first_error = None;
        for (i, (_, _, (key, live), error)) in jobs.into_iter().enumerate() {
            if !stream {
                if i != 0 {
                    out.push(b',');
                }
                out.extend_from_slice(&live.reply);
            }
            self.games.insert(key, live);
            if first_error.is_none() {
                first_error = error;
            }
        }
        if !stream {
            out.push(b']');
        }
        if let Some(error) = first_error {
            return Some(Err(error));
        }
        Some(send.and_then(|()| {
            if stream {
                encode(out, json!({"$battle_stream":requests.len()}))?;
            }
            Ok(())
        }))
    }

    fn try_parallel_line(&mut self, line: &str, out: &mut Vec<u8>) -> io::Result<bool> {
        if self.pool.is_none() || !line.contains("\"batch\"") {
            return Ok(false);
        }
        let Ok(batch) = serde_json::from_str::<Batch<'_>>(line) else {
            return Ok(false);
        };
        if batch.op != "batch" {
            return Ok(false);
        }
        let id = batch.id.map_or("null", RawValue::get);
        out.extend_from_slice(b"{\"id\":");
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(b",\"result\":");
        match self.parallel_steps(&batch.requests, id, out) {
            Some(Ok(())) => out.push(b'}'),
            Some(Err(error)) => {
                self.discard_observations();
                out.clear();
                out.extend_from_slice(b"{\"id\":");
                out.extend_from_slice(id.as_bytes());
                out.extend_from_slice(b",\"error\":");
                serde_json::to_writer(&mut *out, &error)?;
                out.push(b'}');
            }
            None => {
                out.clear();
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn discard_observations(&mut self) {
        if self.observations.delta() {
            for game in self.games.values_mut() {
                if let Some(delta) = &mut game.delta {
                    **delta = ObservationDelta::default();
                }
            }
        }
    }

    fn dispatch(&mut self, query: &Value, out: &mut Vec<u8>) -> Result<(), String> {
        let op = query["op"].as_str().ok_or("missing operation")?;
        if op == "ping" {
            return encode(
                out,
                json!({"format":FORMAT,"revision":DEX.revision,"backend":"rust","scope":
                    if self.verified.is_some() { "verified-corpus" } else { "native-validation" }}),
            );
        }
        if op == "batch" {
            let requests = query["requests"]
                .as_array()
                .ok_or("batch must contain requests")?;
            out.push(b'[');
            for (index, request) in requests.iter().enumerate() {
                if index != 0 {
                    out.push(b',');
                }
                self.dispatch_one(request, out)?;
            }
            out.push(b']');
            return Ok(());
        }
        self.dispatch_one(query, out)
    }

    fn dispatch_one(&mut self, query: &Value, out: &mut Vec<u8>) -> Result<(), String> {
        match query["op"].as_str() {
            Some("validate") => return validate(query, out),
            Some("tactics_metadata") => return encode(out, tactics::metadata()),
            Some("calculate") => return encode(out, tactics::calculate_many(&query["queries"])?),
            Some("lookahead") => return encode(out, lookahead::evaluate(query)?),
            Some("new" | "step" | "close" | "trace") => {}
            Some(op) => return Err(format!("not ported: operation {op}")),
            None => return Err("missing operation".into()),
        }
        let key = query["game"].as_str().ok_or("game must be a string")?;
        match query["op"].as_str().unwrap() {
            "new" => {
                let teams = query["teams"]
                    .as_array()
                    .filter(|t| t.len() == 2)
                    .ok_or("expected two rosters")?;
                if let Some(verified) = &self.verified {
                    let allowed = verified["teams"]
                        .as_array()
                        .expect("verified roster array checked at startup");
                    if !teams
                        .iter()
                        .all(|team| allowed.iter().any(|row| &row["team"] == team))
                    {
                        return Err(
                            "expected an exact roster from the loaded verified corpus".into()
                        );
                    }
                }
                let roster = |i: usize| {
                    teams[i]
                        .as_array()
                        .cloned()
                        .ok_or("roster must be an array")
                };
                let teams = [roster(0)?, roster(1)?];
                let seed = if let Some(seed) = query["seed"].as_str() {
                    seed.parse::<Seed>().map_err(|e| e.to_string())?
                } else {
                    Seed::Gen5(
                        serde_json::from_value(query["seed"].clone()).map_err(|e| e.to_string())?,
                    )
                };
                let max_turns = query["max_turns"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(200);
                let training = query["training"].as_bool().unwrap_or(false);
                let game = if self.verified.is_some() {
                    Game::new_prevalidated(teams, seed, max_turns, training)?
                } else {
                    Game::new(teams, seed, max_turns, training)?
                };
                let mut live = LiveGame {
                    game,
                    delta: (training && self.observations.delta())
                        .then(Box::<ObservationDelta>::default),
                    reply: Vec::new(),
                    plan: None,
                };
                live.encode(out, key, self.observations)?;
                self.games.insert(key.into(), Box::new(live));
                Ok(())
            }
            "step" => {
                let actions: [Option<usize>; 2] =
                    Deserialize::deserialize(&query["actions"]).map_err(|e| e.to_string())?;
                let game = self.games.get_mut(key).ok_or("game does not exist")?;
                game.step(actions)?;
                game.encode(out, key, self.observations)
            }
            "trace" => encode(
                out,
                self.games
                    .get(key)
                    .ok_or("game does not exist")?
                    .game
                    .trace(),
            ),
            "close" => {
                self.games.remove(key);
                if self.observations.delta() {
                    #[derive(Serialize)]
                    struct Closed<'a> {
                        #[serde(rename = "$battle_closed")]
                        key: &'a str,
                    }
                    encode(out, Closed { key })
                } else {
                    encode(out, true)
                }
            }
            _ => unreachable!(),
        }
    }
}

fn validate(query: &Value, out: &mut Vec<u8>) -> Result<(), String> {
    let validator = TeamValidator::new(FORMAT).map_err(|e| e.to_string())?;
    let results: Result<Vec<_>, String> = if query["teams"].is_null() {
        query["sets"]
            .as_array()
            .ok_or("validate must contain sets or teams")?
            .iter()
            .map(|set| validator.validate_set(set).map_err(|e| e.to_string()))
            .collect()
    } else {
        query["teams"]
            .as_array()
            .ok_or("teams must be an array")?
            .iter()
            .map(|team| {
                let team = team.as_array().ok_or("roster must be an array")?;
                validator.validate_team(team).map_err(|e| e.to_string())
            })
            .collect()
    };
    encode(out, results?)
}

fn main() -> io::Result<()> {
    let mut worker = Worker::new().map_err(io::Error::other)?;
    let mut stdin = spin::Requests::stdin(worker.spin);
    let mut stdout = io::stdout();
    let mut line = String::new();
    let mut out = Vec::new();
    while stdin.read_line(&mut line)? != 0 {
        out.clear();
        if worker.try_parallel_line(&line, &mut out)? {
            out.push(b'\n');
            stdout.write_all(&out)?;
            stdout.flush()?;
            line.clear();
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(query) => {
                out.extend_from_slice(b"{\"id\":");
                serde_json::to_writer(&mut out, &query["id"])?;
                out.extend_from_slice(b",\"result\":");
                if let Err(error) = worker.dispatch(&query, &mut out) {
                    worker.discard_observations();
                    out.clear();
                    serde_json::to_writer(&mut out, &json!({"id":query["id"],"error":error}))?;
                } else {
                    out.push(b'}');
                }
            }
            Err(e) => {
                worker.discard_observations();
                serde_json::to_writer(&mut out, &json!({"error":e.to_string()}))?;
            }
        }
        out.push(b'\n');
        stdout.write_all(&out)?;
        stdout.flush()?;
        line.clear();
    }
    Ok(())
}
