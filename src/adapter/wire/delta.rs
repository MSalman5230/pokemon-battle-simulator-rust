//! Lossless, per-game wire deltas. Legacy observations and deltas serialize
//! the same field projections. Only the transmission of unchanged data differs.

use super::{
    binary::{self, Interner},
    *,
};

type Error = serde_json::Error;
type Result<T = ()> = std::result::Result<T, Error>;

/// Writes delta structure either as JSON text or as a binary value stream.
/// Both codecs emit the same values in the same order.
trait Codec {
    const BINARY: bool;
    fn value<T: Serialize + ?Sized>(&mut self, out: &mut Vec<u8>, value: &T) -> Result;
    fn uint(&mut self, out: &mut Vec<u8>, value: usize);
    fn comma(&mut self, out: &mut Vec<u8>);
    fn open_array(&mut self, out: &mut Vec<u8>);
    fn close_array(&mut self, out: &mut Vec<u8>);
    fn open_object(&mut self, out: &mut Vec<u8>);
    fn close_object(&mut self, out: &mut Vec<u8>);
    fn key(&mut self, out: &mut Vec<u8>, name: &str) -> Result;
    fn null(&mut self, out: &mut Vec<u8>);

    fn separate(&mut self, out: &mut Vec<u8>, needs_comma: &mut bool) {
        if *needs_comma {
            self.comma(out);
        }
        *needs_comma = true;
    }
}

struct Json;

impl Codec for Json {
    const BINARY: bool = false;
    fn value<T: Serialize + ?Sized>(&mut self, out: &mut Vec<u8>, value: &T) -> Result {
        serde_json::to_writer(out, value)
    }
    fn uint(&mut self, out: &mut Vec<u8>, value: usize) {
        let mut buffer = itoa_buffer();
        out.extend_from_slice(format_usize(&mut buffer, value));
    }
    fn comma(&mut self, out: &mut Vec<u8>) {
        out.push(b',');
    }
    fn open_array(&mut self, out: &mut Vec<u8>) {
        out.push(b'[');
    }
    fn close_array(&mut self, out: &mut Vec<u8>) {
        out.push(b']');
    }
    fn open_object(&mut self, out: &mut Vec<u8>) {
        out.push(b'{');
    }
    fn close_object(&mut self, out: &mut Vec<u8>) {
        out.push(b'}');
    }
    fn key(&mut self, out: &mut Vec<u8>, name: &str) -> Result {
        serde_json::to_writer(&mut *out, name)?;
        out.push(b':');
        Ok(())
    }
    fn null(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"null");
    }
}

fn itoa_buffer() -> [u8; 20] {
    [0; 20]
}

fn format_usize(buffer: &mut [u8; 20], mut value: usize) -> &[u8] {
    let mut start = buffer.len();
    loop {
        start -= 1;
        buffer[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return &buffer[start..];
        }
    }
}

struct Binary<'a>(&'a mut Interner);

impl Codec for Binary<'_> {
    const BINARY: bool = true;
    fn value<T: Serialize + ?Sized>(&mut self, out: &mut Vec<u8>, value: &T) -> Result {
        Ok(binary::write(out, self.0, value)?)
    }
    fn uint(&mut self, out: &mut Vec<u8>, value: usize) {
        binary::uint(out, value as u64);
    }
    fn comma(&mut self, _out: &mut Vec<u8>) {}
    fn open_array(&mut self, out: &mut Vec<u8>) {
        out.push(b'[');
    }
    fn close_array(&mut self, out: &mut Vec<u8>) {
        out.push(b'~');
    }
    fn open_object(&mut self, out: &mut Vec<u8>) {
        out.push(b'O');
    }
    fn close_object(&mut self, out: &mut Vec<u8>) {
        out.push(b'~');
    }
    fn key(&mut self, out: &mut Vec<u8>, name: &str) -> Result {
        binary::uint(out, u64::from(self.0.id(name)));
        Ok(())
    }
    fn null(&mut self, out: &mut Vec<u8>) {
        out.push(b'N');
    }
}

/// The last observations transmitted for a single game on one connection.
/// Replace with the default after a discarded reply or a game reset.
#[derive(Default)]
pub struct ObservationDelta {
    sequence: usize,
    views: [ViewDelta; 2],
    scratch: Vec<u8>,
    mon_scratch: MonFields,
    shared_projection: Option<bool>,
    strings: Interner,
    body: Vec<u8>,
}

#[derive(Default)]
struct ViewDelta {
    fields: Vec<Vec<u8>>,
    own: [Vec<u8>; 6],
    opponent: [Vec<u8>; 6],
    packed_own: [MonFields; 6],
    packed_opp: [MonFields; 6],
    opp_revisions: [Option<usize>; 6],
    bench: [Option<BenchState>; 6],
    native: [NativeVersions; 6],
    history_count: usize,
    history_len: usize,
}

impl ObservationDelta {
    pub fn write_json(
        &mut self,
        out: &mut Vec<u8>,
        game_key: &str,
        result: &GameResult<'_>,
    ) -> Result {
        self.reset_if_projection_changed(result);
        self.write(out, game_key, result, false, &mut Json)
    }

    pub fn write_packed_json(
        &mut self,
        out: &mut Vec<u8>,
        game_key: &str,
        result: &GameResult<'_>,
    ) -> Result {
        self.reset_if_projection_changed(result);
        self.write(out, game_key, result, true, &mut Json)
    }

    /// Write a `battle-delta-v4` JSON string. It carries the same packed
    /// delta as `write_packed_json`, with binary values and per-game strings.
    pub fn write_binary(
        &mut self,
        out: &mut Vec<u8>,
        game_key: &str,
        result: &GameResult<'_>,
    ) -> Result {
        self.reset_if_projection_changed(result);
        if self.sequence == 0 {
            self.strings = Interner::default();
        }
        let start = self.strings.len();
        let mut strings = std::mem::take(&mut self.strings);
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        let sequence = self.sequence;
        let shared = self.shared_projection == Some(true);
        let written = self.write(&mut body, game_key, result, true, &mut Binary(&mut strings));
        self.strings = strings;
        written?;
        out.extend_from_slice(b"\"$battle_delta_v4:");
        binary::definition(out, game_key);
        binary::uint(out, sequence as u64);
        out.push(if shared { b'S' } else { b'P' });
        self.strings.write_definitions(out, start);
        out.extend_from_slice(&body);
        out.push(b'"');
        self.body = body;
        Ok(())
    }

    fn reset_if_projection_changed(&mut self, result: &GameResult<'_>) {
        let shared = matches!(result.game.public, Projections::Shared(_));
        if self
            .shared_projection
            .is_some_and(|was_shared| was_shared != shared)
        {
            // A rebuilt viewer projection uses a new set of mutation
            // revisions. Never compare those revisions with the old bases.
            *self = Self::default();
        }
        self.shared_projection = Some(shared);
    }

    fn write<C: Codec>(
        &mut self,
        out: &mut Vec<u8>,
        game_key: &str,
        result: &GameResult<'_>,
        packed: bool,
        codec: &mut C,
    ) -> Result {
        let game = result.game;
        debug_assert!(game.training);
        let shared = self.shared_projection == Some(true);
        let reuse_public = packed && shared;
        if C::BINARY {
            codec.open_array(out);
        } else {
            out.extend_from_slice(if reuse_public {
                b"{\"$battle_delta_v3\":["
            } else if packed {
                b"{\"$battle_delta_v2\":["
            } else {
                b"{\"$battle_delta_v1\":["
            });
            serde_json::to_writer(&mut *out, game_key)?;
            out.push(b',');
            serde_json::to_writer(&mut *out, &self.sequence)?;
            out.push(b',');
        }
        codec.open_array(out);
        for (i, player) in Player::ALL.into_iter().enumerate() {
            if i != 0 {
                codec.comma(out);
            }
            self.views[i].write(
                out,
                &mut self.scratch,
                packed.then_some(&mut self.mon_scratch),
                reuse_public,
                WireView {
                    game,
                    player,
                    critic: false,
                    legal: &result.legal[i],
                    encoding: Encoding::Json,
                },
                codec,
            )?;
        }
        codec.close_array(out);
        codec.comma(out);
        codec.value(
            out,
            &(
                game.ended(),
                game.truncated,
                game.battle().winner().map(Player::index),
            ),
        )?;
        if self.sequence == 0 {
            // Original sets never change while a game is live. Send them once
            // with the snapshot and reuse them across subsequent own-slot updates.
            codec.comma(out);
            codec.value(out, game.teams.as_ref())?;
            if reuse_public {
                let refs = Player::ALL.map(|player| {
                    OwnRoster {
                        game,
                        player,
                        json: true,
                    }
                    .slots()
                    .map(|mon| mon.public_slot)
                    .collect::<Vec<_>>()
                });
                codec.comma(out);
                codec.value(out, &refs)?;
            }
        }
        if C::BINARY {
            codec.close_array(out);
        } else {
            out.extend_from_slice(b"]}");
        }
        self.sequence += 1;
        Ok(())
    }
}

impl ViewDelta {
    fn write<C: Codec>(
        &mut self,
        out: &mut Vec<u8>,
        scratch: &mut Vec<u8>,
        mut packed: Option<&mut MonFields>,
        reuse_public: bool,
        view: WireView<'_>,
        codec: &mut C,
    ) -> Result {
        codec.open_array(out);
        codec.open_object(out);
        let mut fields = DeltaFields {
            out,
            scratch,
            previous: &mut self.fields,
            index: 0,
            comma: false,
            codec: &mut *codec,
        };
        view.header(&mut fields)?;
        view.details(&mut fields, packed.is_some())?;
        view.tail(&mut fields)?;
        codec.close_object(out);
        codec.comma(out);
        codec.open_array(out);

        let roster = OwnRoster {
            game: view.game,
            player: view.player,
            json: true,
        };
        let mut comma = false;
        for mut mon in roster.slots() {
            mon.include_set = false;
            if let Some(temp) = packed.as_deref_mut() {
                let previous = &mut self.bench[mon.slot];
                if previous.as_ref().is_some_and(|base| base.matches(&mon)) {
                    continue;
                }
                *previous = BenchState::capture(&mon);
                temp.clear();
                let versions = self.native[mon.slot].observe(&mon);
                mon.fields(
                    &mut ReuseColumns(temp, &self.packed_own[mon.slot], &mut *codec, versions),
                    true,
                    reuse_public,
                )?;
                temp.emit(
                    out,
                    &mut comma,
                    mon.slot,
                    &mut self.packed_own[mon.slot],
                    codec,
                );
                continue;
            }
            assert!(!C::BINARY, "binary observations are always packed");
            let previous = &mut self.own[mon.slot];
            if let Some(raw) = mon.cached_unselected() {
                write_slot(out, &mut comma, mon.slot, previous, raw.get().as_bytes())?;
            } else {
                scratch.clear();
                serde_json::to_writer(&mut *scratch, &mon)?;
                write_slot(out, &mut comma, mon.slot, previous, scratch)?;
            }
        }
        codec.close_array(out);
        codec.comma(out);
        codec.open_array(out);
        let index = view.player.index();
        let public = view.game.public.view(view.player);
        let mut comma = false;
        for (slot, (mon, previous)) in public.teams[view.player.foe().index()]
            .iter()
            .zip(&mut self.opponent)
            .enumerate()
        {
            if let Some(temp) = packed.as_deref_mut() {
                if self.opp_revisions[slot] == Some(mon.revision) {
                    continue;
                }
                temp.clear();
                let mut columns = ReuseColumns(temp, &self.packed_opp[slot], &mut *codec, None);
                for (key, value, revision) in mon.revisions() {
                    if key != "nickname" {
                        columns.visible_field(key, value, revision)?;
                    }
                }
                temp.emit(out, &mut comma, slot, &mut self.packed_opp[slot], codec);
                self.opp_revisions[slot] = Some(mon.revision);
                continue;
            }
            let raw = mon.encoded(|mon| to_raw_value(&OppMon(mon)).unwrap());
            write_slot(out, &mut comma, slot, previous, raw.get().as_bytes())?;
        }
        codec.close_array(out);
        codec.comma(out);
        if public.history_count == self.history_count {
            codec.null(out);
        } else {
            let first = public.history_count - public.history.len();
            let drop = first
                .saturating_sub(self.history_count - self.history_len)
                .min(self.history_len);
            let skip = self.history_count.saturating_sub(first);
            codec.open_array(out);
            codec.uint(out, drop);
            for event in public.history.iter().skip(skip) {
                codec.comma(out);
                if packed.is_some()
                    && let HistoryEntry::Move {
                        turn,
                        side,
                        move_id,
                        actor,
                        species,
                        order,
                    } = event
                {
                    codec.value(
                        out,
                        &(
                            turn,
                            usize::from(*side != index),
                            move_id,
                            actor,
                            species,
                            order,
                        ),
                    )?;
                } else {
                    codec.value(out, &HistoryLine(event, index))?;
                }
            }
            codec.close_array(out);
            self.history_count = public.history_count;
            self.history_len = public.history.len();
        }
        codec.close_array(out);
        Ok(())
    }
}

// Compare the fields of the native projection, not guessed turn activity.
// A bench member can still have HP, status, moves and other data changed.
struct BenchState {
    public_revision: usize,
    selected: Option<bool>,
    native: Option<BenchNative>,
}

struct BenchNative {
    species: &'static str,
    hp: u32,
    max_hp: u32,
    stats: crate::mechanics::Stats,
    status: &'static str,
    boosts: [i8; STATS.len()],
    types: Vec<&'static str>,
    hits: u32,
    volatiles: Vec<&'static str>,
    moves: Vec<(String, u8, u8, bool)>,
    item: String,
    ability: String,
}

impl BenchState {
    fn capture(mon: &OwnMon<'_>) -> Option<Self> {
        (!mon.active).then(|| Self {
            public_revision: mon.visible.revision,
            selected: mon.selected,
            native: mon.actual.map(|p| BenchNative {
                species: p.species.name.as_str(),
                hp: p.hp,
                max_hp: p.max_hp.get(),
                stats: p.stats,
                status: p.status.id(),
                boosts: STATS.map(|stat| p.boosts.get(stat)),
                types: p.types().collect(),
                hits: p.times_attacked,
                volatiles: p.volatile_ids().to_vec(),
                moves: p
                    .moves
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        (
                            m.id.clone(),
                            m.pp,
                            m.max_pp,
                            mon.battle
                                .actual_move_disabled(mon.player, mon.party_slot.unwrap(), i),
                        )
                    })
                    .collect(),
                item: p.item.clone(),
                ability: p.ability.clone(),
            }),
        })
    }

    fn matches(&self, mon: &OwnMon<'_>) -> bool {
        if mon.active
            || mon.visible.revision != self.public_revision
            || mon.selected != self.selected
        {
            return false;
        }
        match (&self.native, mon.actual) {
            (None, None) => true,
            (Some(base), Some(p)) => {
                base.species == p.species.name
                    && base.hp == p.hp
                    && base.max_hp == p.max_hp.get()
                    && base.stats == p.stats
                    && base.status == p.status.id()
                    && base.boosts == STATS.map(|stat| p.boosts.get(stat))
                    && p.types().eq(base.types.iter().copied())
                    && base.hits == p.times_attacked
                    && base.volatiles == p.volatile_ids()
                    && base.item == p.item
                    && base.ability == p.ability
                    && base.moves.len() == p.moves.len()
                    && base.moves.iter().zip(&p.moves).enumerate().all(
                        |(i, ((id, pp, maxpp, disabled), m))| {
                            id == &m.id
                                && *pp == m.pp
                                && *maxpp == m.max_pp
                                && *disabled
                                    == mon.battle.actual_move_disabled(
                                        mon.player,
                                        mon.party_slot.unwrap(),
                                        i,
                                    )
                        },
                    )
            }
            _ => false,
        }
    }
}

struct DeltaFields<'a, C> {
    out: &'a mut Vec<u8>,
    scratch: &'a mut Vec<u8>,
    previous: &'a mut Vec<Vec<u8>>,
    index: usize,
    comma: bool,
    codec: &'a mut C,
}

impl<C: Codec> ViewFields for DeltaFields<'_, C> {
    type Error = Error;

    fn field(&mut self, name: &str, value: &(impl Serialize + ?Sized)) -> Result {
        self.scratch.clear();
        self.codec.value(self.scratch, value)?;
        if self.index == self.previous.len() {
            self.previous.push(Vec::new());
        }
        let previous = &mut self.previous[self.index];
        self.index += 1;
        if *previous != *self.scratch {
            self.codec.separate(self.out, &mut self.comma);
            self.codec.key(self.out, name)?;
            self.out.extend_from_slice(self.scratch);
            std::mem::swap(previous, self.scratch);
        }
        Ok(())
    }
}

const EXTRA_FIELDS: [&str; 9] = [
    "current_hp",
    "max_hp",
    "stats",
    "volatile_ids",
    "index",
    "selected",
    "move2",
    "move3",
    "move4",
];
const MON_FIELD_COUNT: usize = public::MON_FIELDS.len() + EXTRA_FIELDS.len();

#[cfg(test)]
mod tests {
    use super::{super::column, *};

    #[test]
    fn packed_column_constants_match_names() {
        let index = |name| {
            public::field_index(name)
                .or_else(|| {
                    EXTRA_FIELDS
                        .iter()
                        .position(|key| *key == name)
                        .map(|i| i + public::MON_FIELDS.len())
                })
                .unwrap()
        };
        for (name, value) in [
            ("species", column::SPECIES),
            ("hp", column::HP),
            ("status", column::STATUS),
            ("boosts", column::BOOSTS),
            ("moves", column::MOVES),
            ("item", column::ITEM),
            ("ability", column::ABILITY),
            ("active", column::ACTIVE),
            ("fainted", column::FAINTED),
            ("types", column::TYPES),
            ("times_attacked", column::TIMES_ATTACKED),
            ("identity_uncertain", column::IDENTITY_UNCERTAIN),
            ("nickname", column::NICKNAME),
            ("current_hp", column::CURRENT_HP),
            ("max_hp", column::MAX_HP),
            ("stats", column::STATS),
            ("volatile_ids", column::VOLATILE_IDS),
            ("index", column::INDEX),
            ("selected", column::SELECTED),
        ] {
            assert_eq!(index(name), value, "{name}");
        }
        for (name, value) in PACKED_MOVE_COLUMNS.iter().zip(column::MOVES_PACKED) {
            assert_eq!(index(name), value, "{name}");
        }
    }
}

#[derive(Default)]
struct MonFields {
    bytes: Vec<u8>,
    offsets: [(usize, usize); MON_FIELD_COUNT],
    mask: u32,
    cached: u32,
    from_previous: u32,
    versions: [usize; MON_FIELD_COUNT],
}

/// Writes the columns of one slot, reusing the previous bytes of any column
/// whose version is unchanged. Public columns use projection revisions and
/// battle-state columns of an own slot use `NativeVersions`.
struct ReuseColumns<'a, C>(
    &'a mut MonFields,
    &'a MonFields,
    &'a mut C,
    Option<&'a [usize; MON_FIELD_COUNT]>,
);

impl<C: Codec> ReuseColumns<'_, C> {
    fn versioned(
        &mut self,
        column: usize,
        version: usize,
        value: &(impl Serialize + ?Sized),
    ) -> Result {
        let flag = 1 << column;
        if self.1.cached & flag != 0 && self.1.versions[column] == version {
            self.0.from_previous |= flag;
        } else {
            let start = self.0.bytes.len();
            self.2.value(&mut self.0.bytes, value)?;
            self.0.offsets[column] = (start, self.0.bytes.len());
        }
        self.0.mask |= flag;
        self.0.cached |= flag;
        self.0.versions[column] = version;
        Ok(())
    }
}

impl<C: Codec> ViewFields for ReuseColumns<'_, C> {
    type Error = Error;

    fn field(&mut self, name: &str, value: &(impl Serialize + ?Sized)) -> Result {
        self.0.field(name, value, self.2)
    }

    fn column(&mut self, column: usize, _name: &str, value: &(impl Serialize + ?Sized)) -> Result {
        match self.3.map(|versions| versions[column]) {
            Some(version) if version != 0 => self.versioned(column, version, value),
            _ => self.0.field_at(column, value, self.2),
        }
    }

    fn visible_field(
        &mut self,
        name: &str,
        value: &Value,
        revision: Option<(usize, usize)>,
    ) -> Result {
        let Some((column, version)) = revision else {
            return self.field(name, value);
        };
        self.versioned(column, version, value)
    }
}

// Native versions never collide with public projection revisions.
const NATIVE_VERSION: usize = 1 << 48;

/// Versions of the battle-state columns most recently written for one own
/// slot. A column's version changes exactly when its typed source changes.
#[derive(Default)]
struct NativeVersions {
    snapshot: Option<NativeSnapshot>,
    versions: [usize; MON_FIELD_COUNT],
    next: usize,
}

struct NativeSnapshot {
    species: &'static str,
    hp: u32,
    max_hp: u32,
    stats: crate::mechanics::Stats,
    status: &'static str,
    boosts: [i8; STATS.len()],
    types: Vec<&'static str>,
    active: bool,
    hits: u32,
    volatiles: Vec<&'static str>,
    moves: Vec<(String, u8, u8, bool)>,
    item: String,
    ability: String,
    slot: usize,
    selected: Option<bool>,
}

impl NativeVersions {
    fn observe(&mut self, mon: &OwnMon<'_>) -> Option<&[usize; MON_FIELD_COUNT]> {
        let p = mon.actual?;
        let disabled = |i| {
            mon.battle
                .actual_move_disabled(mon.player, mon.party_slot.unwrap(), i)
        };
        let mut changed = 0u32;
        let snapshot = match &mut self.snapshot {
            Some(snapshot) => {
                let mut mark = |column: usize, same: bool| {
                    if !same {
                        changed |= 1 << column;
                    }
                };
                mark(column::SPECIES, snapshot.species == p.species.name);
                mark(
                    column::HP,
                    snapshot.hp == p.hp && snapshot.max_hp == p.max_hp.get(),
                );
                mark(column::CURRENT_HP, snapshot.hp == p.hp);
                mark(column::MAX_HP, snapshot.max_hp == p.max_hp.get());
                mark(column::FAINTED, (snapshot.hp == 0) == (p.hp == 0));
                mark(column::STATS, snapshot.stats == p.stats);
                mark(column::STATUS, snapshot.status == p.status.id());
                mark(
                    column::BOOSTS,
                    snapshot.boosts == STATS.map(|stat| p.boosts.get(stat)),
                );
                mark(column::TYPES, p.types().eq(snapshot.types.iter().copied()));
                mark(column::ACTIVE, snapshot.active == mon.active);
                mark(column::TIMES_ATTACKED, snapshot.hits == p.times_attacked);
                mark(column::VOLATILE_IDS, snapshot.volatiles == p.volatile_ids());
                mark(column::ITEM, snapshot.item == p.item);
                mark(column::ABILITY, snapshot.ability == p.ability);
                mark(column::INDEX, snapshot.slot == mon.slot);
                mark(column::SELECTED, snapshot.selected == mon.selected);
                if snapshot.moves.len() != p.moves.len() {
                    for column in column::MOVES_PACKED {
                        changed |= 1 << column;
                    }
                } else {
                    for (i, ((id, pp, max_pp, was_disabled), m)) in
                        snapshot.moves.iter().zip(&p.moves).enumerate()
                    {
                        if *id != m.id
                            || *pp != m.pp
                            || *max_pp != m.max_pp
                            || *was_disabled != disabled(i)
                        {
                            // A list of moves is one column. Otherwise each
                            // packed move has its own column.
                            changed |= 1
                                << column::MOVES_PACKED
                                    .get(i)
                                    .copied()
                                    .filter(|_| (1..=4).contains(&p.moves.len()))
                                    .unwrap_or(column::MOVES);
                        }
                    }
                }
                if changed == 0 {
                    return Some(&self.versions);
                }
                snapshot
            }
            None => {
                changed = u32::MAX;
                self.snapshot.insert(NativeSnapshot {
                    species: "",
                    hp: 0,
                    max_hp: 0,
                    stats: p.stats,
                    status: "",
                    boosts: [0; STATS.len()],
                    types: Vec::new(),
                    active: false,
                    hits: 0,
                    volatiles: Vec::new(),
                    moves: Vec::new(),
                    item: String::new(),
                    ability: String::new(),
                    slot: 0,
                    selected: None,
                })
            }
        };
        snapshot.species = p.species.name.as_str();
        snapshot.hp = p.hp;
        snapshot.max_hp = p.max_hp.get();
        snapshot.stats = p.stats;
        snapshot.status = p.status.id();
        snapshot.boosts = STATS.map(|stat| p.boosts.get(stat));
        snapshot.types.clear();
        snapshot.types.extend(p.types());
        snapshot.active = mon.active;
        snapshot.hits = p.times_attacked;
        snapshot.volatiles.clear();
        snapshot.volatiles.extend_from_slice(p.volatile_ids());
        snapshot.moves.truncate(p.moves.len());
        for (i, m) in p.moves.iter().enumerate() {
            let row = (m.id.clone(), m.pp, m.max_pp, disabled(i));
            if let Some(saved) = snapshot.moves.get_mut(i) {
                if *saved != row {
                    *saved = row;
                }
            } else {
                snapshot.moves.push(row);
            }
        }
        if snapshot.item != p.item {
            snapshot.item.clone_from(&p.item);
        }
        if snapshot.ability != p.ability {
            snapshot.ability.clone_from(&p.ability);
        }
        snapshot.slot = mon.slot;
        snapshot.selected = mon.selected;
        for column in 0..MON_FIELD_COUNT {
            if changed & (1 << column) != 0 {
                self.next += 1;
                self.versions[column] = NATIVE_VERSION + self.next;
            }
        }
        Some(&self.versions)
    }
}

impl MonFields {
    fn field<C: Codec>(
        &mut self,
        name: &str,
        value: &(impl Serialize + ?Sized),
        codec: &mut C,
    ) -> Result {
        let column = public::field_index(name)
            .or_else(|| {
                EXTRA_FIELDS
                    .iter()
                    .position(|key| *key == name)
                    .map(|i| i + public::MON_FIELDS.len())
            })
            .ok_or_else(|| {
                <Error as serde::ser::Error>::custom(format_args!(
                    "Unknown packed observation column {name}"
                ))
            })?;
        self.field_at(column, value, codec)
    }

    fn field_at<C: Codec>(
        &mut self,
        column: usize,
        value: &(impl Serialize + ?Sized),
        codec: &mut C,
    ) -> Result {
        let start = self.bytes.len();
        codec.value(&mut self.bytes, value)?;
        self.offsets[column] = (start, self.bytes.len());
        self.mask |= 1 << column;
        Ok(())
    }
}

impl MonFields {
    fn clear(&mut self) {
        self.bytes.clear();
        self.mask = 0;
        self.cached = 0;
        self.from_previous = 0;
    }

    fn value(&self, column: usize) -> &[u8] {
        let (start, end) = self.offsets[column];
        &self.bytes[start..end]
    }

    fn emit<C: Codec>(
        &mut self,
        out: &mut Vec<u8>,
        pending: &mut bool,
        slot: usize,
        previous: &mut Self,
        codec: &mut C,
    ) {
        let mut changed = self.mask & !previous.mask;
        let mut old_columns = self.mask & previous.mask & !self.from_previous;
        while old_columns != 0 {
            let column = old_columns.trailing_zeros() as usize;
            let bit = 1 << column;
            old_columns ^= bit;
            if self.value(column) != previous.value(column) {
                changed |= bit;
            }
        }
        if changed == 0 && self.mask == previous.mask {
            return;
        }
        codec.separate(out, pending);
        codec.uint(out, slot);
        codec.comma(out);
        codec.open_array(out);
        codec.uint(out, self.mask as usize);
        codec.comma(out);
        codec.uint(out, changed as usize);
        while changed != 0 {
            let column = changed.trailing_zeros() as usize;
            changed ^= 1 << column;
            codec.comma(out);
            out.extend_from_slice(self.value(column));
        }
        codec.close_array(out);
        // Reused bytes only need to be copied when saving a changed row. A
        // row with no changes retains its entire previous buffer.
        while self.from_previous != 0 {
            let column = self.from_previous.trailing_zeros() as usize;
            self.from_previous ^= 1 << column;
            let start = self.bytes.len();
            self.bytes.extend_from_slice(previous.value(column));
            self.offsets[column] = (start, self.bytes.len());
        }
        std::mem::swap(self, previous);
    }
}

fn write_slot(
    out: &mut Vec<u8>,
    needs_comma: &mut bool,
    slot: usize,
    previous: &mut Vec<u8>,
    value: &[u8],
) -> Result {
    if value != previous {
        comma(out, needs_comma);
        serde_json::to_writer(&mut *out, &slot)?;
        out.push(b',');
        out.extend_from_slice(value);
        previous.clear();
        previous.extend_from_slice(value);
    }
    Ok(())
}

fn comma(out: &mut Vec<u8>, needs_comma: &mut bool) {
    if *needs_comma {
        out.push(b',');
    }
    *needs_comma = true;
}
