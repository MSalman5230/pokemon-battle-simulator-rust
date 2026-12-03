// Decodes one persistent JSON-lines connection. Observations are read-only,
// including their nested data, which is shared across views and replies.
export class DeltaDecoder {
    #games = new Map();

    clear() {
        this.#games.clear();
    }

    expand(result) {
        if (!Array.isArray(result)) return this.#expand(result);
        for (let i = 0; i < result.length; i++) result[i] = this.#expand(result[i]);
        return result;
    }

    #expand(value) {
        if (typeof value === 'string') {
            return value.startsWith(binaryPrefix) ? this.#expandBinary(value) : value;
        }
        if (value?.$battle_closed !== undefined) {
            this.#games.delete(value.$battle_closed);
            return true;
        }
        const shared = !!value?.$battle_delta_v3;
        const delta = value?.$battle_delta_v3 ?? value?.$battle_delta_v2 ?? value?.$battle_delta_v1;
        if (!delta) return value;
        const [key, sequence, patches, status, initialSets, initialRefs] = delta;
        const previous = this.#base(key, sequence);
        return this.#apply(key, sequence, previous, patches, status, initialSets, initialRefs,
            shared, shared || !!value.$battle_delta_v2, undefined);
    }

    #base(key, sequence) {
        const previous = sequence === 0 ? undefined : this.#games.get(key);
        if (sequence !== 0 && previous?.sequence !== sequence - 1) {
            throw new Error(`Missing observation base for game ${key} at sequence ${sequence}`);
        }
        return previous;
    }

    // battle-delta-v4: the packed delta as a binary value stream in one string.
    // Decoding writes changed columns straight into the per-slot buffers and
    // then builds the same objects as the JSON decoder.
    #expandBinary(text) {
        reader.source = text;
        reader.position = binaryPrefix.length;
        const key = definition();
        const sequence = uint();
        const mode = reader.source.charCodeAt(reader.position++);
        if (mode !== 0x53 && mode !== 0x50) throw new Error('Invalid binary observation mode');
        const previous = this.#base(key, sequence);
        const table = reader.strings = previous?.strings ?? [];
        const fieldIds = previous?.fieldIds ?? [];
        for (let count = uint(); count > 0; --count) table.push(definition());
        const state = previous?.state ?? [[[], []], [[], []]];
        expect(0x5b);
        expect(0x5b);
        const patches = [];
        for (let view = 0; view < 2; ++view) {
            expect(0x5b);
            const fields = readFields(fieldIds);
            const own = readRows(state[view][0], true);
            const opponent = readRows(state[view][1], false);
            const history = readHistory();
            expect(0x7e);
            patches.push([fields, own, opponent, history]);
        }
        expect(0x7e);
        expect(0x5b);
        const ended = member(), truncated = member(), winner = member();
        endTuple();
        const initialSets = reader.source.charCodeAt(reader.position) === 0x7e ? undefined : value();
        const initialRefs = reader.source.charCodeAt(reader.position) === 0x7e ? undefined : value();
        expect(0x7e);
        if (reader.position !== reader.source.length) throw new Error('Trailing binary observation data');
        const shared = mode === 0x53;
        const refs = shared ? initialRefs ?? previous?.refs : undefined;
        let p1, p2;
        if (shared) {
            const public1 = builtSlots(patches[0][2], previous?.views[0].opponent, state[0][1], false);
            const public2 = builtSlots(patches[1][2], previous?.views[1].opponent, state[1][1], false);
            const own1 = builtSharedOwn(patches[0][1], previous?.views[0].own, initialSets?.[0],
                refs[0], public2, previous?.views[1].opponent, state[0][0], state[1][1]);
            const own2 = builtSharedOwn(patches[1][1], previous?.views[1].own, initialSets?.[1],
                refs[1], public1, previous?.views[0].opponent, state[1][0], state[0][1]);
            p1 = binaryView(patches[0], previous?.views[0], own1, public1);
            p2 = binaryView(patches[1], previous?.views[1], own2, public2);
        } else {
            for (let view = 0; view < 2; ++view) {
                const own = builtSlots(patches[view][1], previous?.views[view].own, state[view][0], true,
                    initialSets?.[view]);
                const opponent = builtSlots(patches[view][2], previous?.views[view].opponent,
                    state[view][1], false);
                const built = binaryView(patches[view], previous?.views[view], own, opponent);
                if (view === 0) p1 = built;
                else p2 = built;
            }
        }
        const views = [p1, p2];
        this.#games.set(key, {sequence, views, refs, state, strings: table, fieldIds});
        return {
            views, ended, truncated, winner,
            training: {critic_views: [
                packedView(p1, empty, p1.own, p2.own, p1.history),
                packedView(p2, empty, p2.own, p1.own, p2.history),
            ]},
        };
    }

    #apply(key, sequence, previous, patches, [ended, truncated, winner], initialSets, initialRefs,
        shared, packed, table, shapes) {
        const refs = shared ? initialRefs ?? previous?.refs : undefined;
        const state = previous?.state ?? [[[], []], [[], []]];
        let p1, p2;
        if (shared) {
            const public1 = slots(patches[0][2], previous?.views[0].opponent, state[0][1]);
            const public2 = slots(patches[1][2], previous?.views[1].opponent, state[1][1]);
            const own1 = sharedOwn(patches[0][1], previous?.views[0].own, initialSets?.[0],
                refs[0], public2, previous?.views[1].opponent, state[0][0], state[1][1]);
            const own2 = sharedOwn(patches[1][1], previous?.views[1].own, initialSets?.[1],
                refs[1], public1, previous?.views[0].opponent, state[1][0], state[0][1]);
            p1 = expandView(patches[0], previous?.views[0], initialSets?.[0], true, state[0], own1, public1);
            p2 = expandView(patches[1], previous?.views[1], initialSets?.[1], true, state[1], own2, public2);
        } else {
            p1 = expandView(patches[0], previous?.views[0], initialSets?.[0], packed, state[0]);
            p2 = expandView(patches[1], previous?.views[1], initialSets?.[1], packed, state[1]);
        }
        const views = [p1, p2];
        this.#games.set(key, {sequence, views, refs, state, strings: table, shapes});
        const critic = (view, opponent) => packed
            ? packedView(view, empty, view.own, opponent, view.history)
            : {...view, opponent};
        return {
            views, ended, truncated, winner,
            training: {critic_views: [critic(p1, p2.own), critic(p2, p1.own)]},
        };
    }
}

// Binary value reader. Keep in sync with src/adapter/wire/binary.rs.
const binaryPrefix = '$battle_delta_v4:';
// One reader state object keeps property access monomorphic and avoids
// module binding checks in the hot decoding functions.
const reader = {source: '', position: 0, strings: []};
const bits = new DataView(new ArrayBuffer(8));
function uint() {
    let code = reader.source.charCodeAt(reader.position++);
    if (code < 0x43) return code - 0x23;
    let result = code - 0x5d;
    while ((code = reader.source.charCodeAt(reader.position++)) >= 0x5d) result = result * 32 + (code - 0x5d);
    return result * 32 + (code - 0x23);
}

function definition() {
    const header = uint();
    const length = Math.floor(header / 2);
    if (header % 2 === 0) {
        const text = reader.source.slice(reader.position, reader.position + length);
        reader.position += length;
        return text;
    }
    let text = '';
    for (let i = 0; i < length; ++i) text += String.fromCharCode(uint());
    return text;
}

// Scalars are handled here so this stays small enough to inline.
function value() {
    const code = reader.source.charCodeAt(reader.position);
    if (code < 0x43) return uint();
    if (code >= 0x5d) {
        if (code < 0x7d) return uint();
    } else if (code === 0x53) {
        ++reader.position;
        return reader.strings[uint()];
    } else if (code === 0x46) {
        ++reader.position;
        return false;
    } else if (code === 0x54) {
        ++reader.position;
        return true;
    } else if (code === 0x4e) {
        ++reader.position;
        return null;
    }
    return compound(code);
}

// Missing tuple members are undefined, as in a destructured JSON array.
function member() {
    return reader.source.charCodeAt(reader.position) === 0x7e ? undefined : value();
}

function endTuple() {
    while (reader.source.charCodeAt(reader.position) !== 0x7e) value();
    ++reader.position;
}

function compound(code) {
    ++reader.position;
    switch (code) {
    case 0x5b: {
        const array = [];
        while (reader.source.charCodeAt(reader.position) !== 0x7e) array.push(value());
        ++reader.position;
        return array;
    }
    case 0x4f: {
        const object = {};
        while (reader.source.charCodeAt(reader.position) !== 0x7e) {
            const key = reader.strings[uint()];
            if (key === '__proto__') {
                Object.defineProperty(object, key,
                    {value: value(), enumerable: true, writable: true, configurable: true});
            } else {
                object[key] = value();
            }
        }
        ++reader.position;
        return object;
    }
    case 0x4d: return -uint();
    case 0x44: {
        bits.setUint32(0, uint());
        bits.setUint32(4, uint());
        return bits.getFloat64(0);
    }
    case 0x4c: return Number(definition());
    }
    throw new Error('Invalid binary observation value');
}

// A history patch is null or [drop, ...entries]. Move rows become objects here.
function readHistory() {
    if (reader.source.charCodeAt(reader.position) !== 0x5b) return value();
    ++reader.position;
    const history = [value()];
    while (reader.source.charCodeAt(reader.position) !== 0x7e) {
        if (reader.source.charCodeAt(reader.position) !== 0x5b) {
            history.push(value());
            continue;
        }
        ++reader.position;
        const turn = member(), side = member(), move = member();
        const actor = member(), species = member(), order = member();
        endTuple();
        history.push({turn, side, move, actor, species, order});
    }
    ++reader.position;
    return history;
}

function expect(code) {
    if (reader.source.charCodeAt(reader.position++) !== code) throw new Error('Invalid binary observation structure');
}

// Packed view field IDs. Unknown names are read and ignored, like the
// packed JSON decoder, which only copies these fields into a view.
const viewFields = ['format', 'turn', 'side', 'phase', 'legal', 'weather', 'terrain', 'pseudo',
    'weather_since', 'terrain_since', 'conditions', 'mega', 'faints', 'ended', 'truncated'];
const viewField = new Map(viewFields.map((name, i) => [name, i]));
const LEGAL = 4;

function readFields(fieldIds) {
    expect(0x4f);
    const fields = new Array(viewFields.length);
    while (reader.source.charCodeAt(reader.position) !== 0x7e) {
        const id = uint();
        let field = fieldIds[id];
        if (field === undefined) field = fieldIds[id] = viewField.get(reader.strings[id]) ?? -1;
        if (field === LEGAL) fields[LEGAL] = readLegal();
        else if (field >= 0) fields[field] = value();
        else value();
    }
    ++reader.position;
    return fields;
}

function readLegal() {
    if (reader.source.charCodeAt(reader.position) !== 0x5b) {
        const rows = value();
        return rows === 1 ? preview ??= previewLegal() : rows;
    }
    ++reader.position;
    const rows = [];
    while (reader.source.charCodeAt(reader.position) !== 0x7e) {
        expect(0x5b);
        const id = member(), slot = member(), name = member(), extra = member();
        const revive = member();
        endTuple();
        rows.push(revive === undefined
            ? {id, kind: 'move', slot, move: name, mega: extra,
                choice: (extra ? megaChoices : moveChoices)[slot] ?? `move ${slot + 1}${extra ? ' mega' : ''}`}
            : {id, kind: 'switch', slot, species: name, party_slot: extra, revive,
                choice: switchChoices[extra] ?? `switch ${extra + 1}`});
    }
    ++reader.position;
    return rows;
}

// Returns [slot, mask, changed, ...] after storing each changed column.
function readRows(buffers, own) {
    expect(0x5b);
    const rows = [];
    while (reader.source.charCodeAt(reader.position) !== 0x7e) {
        const slot = uint();
        expect(0x5b);
        const mask = uint();
        const changed = uint();
        const values = buffers[slot] ??= new Array(columns.length);
        for (let remaining = changed; remaining !== 0;) {
            const bit = remaining & -remaining;
            const column = 31 - Math.clz32(bit);
            values[column] = own ? ownColumn(column, value()) : value();
            remaining ^= bit;
        }
        expect(0x7e);
        rows.push(slot, mask, changed);
    }
    ++reader.position;
    return rows;
}

function ownColumn(column, value) {
    if (column >= 29 || (column === 5 && typeof value?.[0] === 'string')) {
        const [id, pp, maxpp, disabled] = value;
        return {id, pp, maxpp, disabled};
    }
    if (column === 5 && Array.isArray(value?.[0])) {
        return value.map(([id, pp, maxpp, disabled]) => ({id, pp, maxpp, disabled}));
    }
    return value;
}

function builtSlots(rows, previous, buffers, own, initialSets) {
    if (rows.length === 0 && previous) return previous;
    const current = previous?.slice() ?? [];
    for (let i = 0; i < rows.length; i += 3) {
        const index = rows[i];
        const set = own ? (initialSets ? initialSets[index] : previous[index].set) : undefined;
        current[index] = buildMon(buffers[index], rows[i + 1], rows[i + 2], own, set, undefined, 0);
    }
    return current;
}

function builtSharedOwn(rows, previous, sets, refs, publicSlots, previousPublic, buffers, publicState) {
    let slots = previous ?? new Array(refs.length);
    let row = 0;
    for (let i = 0; i < refs.length; ++i) {
        const ref = refs[i];
        const base = ref === null ? undefined : publicSlots[ref];
        const values = buffers[i] ??= new Array(columns.length);
        let mask = values[33], changed = 0, found = false;
        if (rows[row] === i) {
            mask = rows[row + 1];
            changed = rows[row + 2];
            found = true;
            row += 3;
        }
        if (!found && (ref === null || base === previousPublic?.[ref])) continue;
        if (slots === previous) slots = previous.slice();
        slots[i] = buildMon(values, mask, changed, true, sets ? sets[i] : previous[i].set, base,
            ref === null ? 0 : publicState[ref][33]);
    }
    return slots;
}

function binaryView([fields, , , history], previous, own, opponent) {
    const base = previous ?? viewObject(fields);
    const past = previous?.history ?? [];
    let current = past;
    if (history) {
        current = past.slice(history[0]);
        for (let i = 1; i < history.length; i++) {
            const event = history[i];
            current.push(Array.isArray(event) ? {
                turn: event[0], side: event[1], move: event[2], actor: event[3], species: event[4], order: event[5],
            } : event);
        }
    }
    return {
        format: fields[0] ?? base.format,
        turn: fields[1] ?? base.turn,
        side: fields[2] ?? base.side,
        phase: fields[3] ?? base.phase,
        own, opponent,
        legal: fields[4] ?? base.legal,
        weather: fields[5] ?? base.weather,
        terrain: fields[6] ?? base.terrain,
        pseudo: fields[7] ?? base.pseudo,
        weather_since: fields[8] ?? base.weather_since,
        terrain_since: fields[9] ?? base.terrain_since,
        conditions: fields[10] ?? base.conditions,
        mega: fields[11] ?? base.mega,
        history: current,
        faints: fields[12] ?? base.faints,
        ended: fields[13] ?? base.ended,
        truncated: fields[14] ?? base.truncated,
    };
}

function viewObject(fields) {
    const view = {};
    for (let i = 0; i < viewFields.length; ++i) view[viewFields[i]] = fields[i];
    return view;
}

// Column IDs form part of the v2 wire contract. Keep in sync with the
// Rust MON_FIELDS/EXTRA_FIELDS and the Python decoder.
const columns = [
    'base_species', 'species', 'hp', 'status', 'boosts', 'moves', 'item', 'ability',
    'seen', 'active', 'fainted', 'types', 'volatiles', 'last_move', 'times_attacked',
    'entry_turn', 'moves_this_stint', 'pp_used', 'first_native_move', 'status_progress',
    'identity_uncertain', 'nickname', 'status_since', 'current_hp', 'max_hp', 'stats',
    'volatile_ids', 'index', 'selected', 'move2', 'move3', 'move4',
];
const shapes = [new Map(), new Map()];
const shapeBase = 2 ** 29;

function unpackMon(row, values, own, set, base, baseMask) {
    // Each game/side/slot has a reusable column buffer. It is never exposed
    // in the materialized observation, which remains unchanged across replies.
    const mask = row ? row[0] : values[33];
    const changes = row ? row[1] : 0;
    let changed = changes;
    for (let i = 2; changed !== 0; ++i) {
        const bit = changed & -changed;
        const column = 31 - Math.clz32(bit);
        const value = row[i];
        if (own && (column >= 29 || (column === 5 && typeof value?.[0] === 'string'))) {
            const [id, pp, maxpp, disabled] = value;
            values[column] = {id, pp, maxpp, disabled};
        } else if (own && column === 5 && Array.isArray(value?.[0])) {
            values[column] = value.map(([id, pp, maxpp, disabled]) => ({id, pp, maxpp, disabled}));
        } else {
            values[column] = value;
        }
        changed ^= bit;
    }
    return buildMon(values, mask, changes, own, set, base, baseMask);
}

// Build a slot object after its changed columns have been stored.
function buildMon(values, mask, changed, own, set, base, baseMask) {
    const movesMask = 0xe0000020;
    const refreshMoves = own && ((changed & movesMask) || ((values[33] ^ mask) & movesMask));
    if (refreshMoves) {
        if (Array.isArray(values[5])) {
            values[32] = values[5];
        } else {
            const moves = [values[5]];
            for (let i = 29; i < 32; ++i) if (mask & (1 << i)) moves.push(values[i]);
            values[32] = moves;
        }
    }
    values[33] = mask;
    const table = shapes[+own];
    const objectMask = mask & 0x1fffffff;
    // Public rows only use the first 23 columns, so the two masks
    // together fit exactly in a JavaScript integer (29 + 23 bits).
    const publicOnly = baseMask & ~objectMask & 0x7fffff;
    const key = objectMask + shapeBase * publicOnly;
    let make = table.get(key);
    if (!make) {
        const fields = [];
        for (let i = 0; i < 29; ++i) {
            if (mask & (1 << i)) fields.push(`${columns[i]}:a[${own && i === 5 ? 32 : i}]`);
            else if (publicOnly & (1 << i)) fields.push(`${columns[i]}:b.${columns[i]}`);
        }
        if (own) fields.push('set:set');
        make = new Function('a', 'set', 'b', `return {${fields.join(',')}}`);
        table.set(key, make);
    }
    return make(values, set, base);
}

function sharedOwn(changes, previous, sets, refs, publicSlots, previousPublic, state, publicState) {
    let slots = previous ?? new Array(refs.length);
    let change = 0;
    for (let i = 0; i < refs.length; ++i) {
        const ref = refs[i];
        const base = ref === null ? undefined : publicSlots[ref];
        let row;
        if (changes[change] === i) {
            row = changes[change + 1];
            change += 2;
        }
        if (!row && (ref === null || base === previousPublic?.[ref])) continue;
        if (slots === previous) slots = previous.slice();
        slots[i] = unpackMon(row, state[i] ??= new Array(columns.length), true,
            sets ? sets[i] : previous[i].set, base, ref === null ? 0 : publicState[ref][33]);
    }
    return slots;
}

function slots(changes, previous, state, own = false, initialSets) {
    if (changes.length === 0 && previous) return previous;
    const current = previous?.slice() ?? [];
    for (let i = 0; i < changes.length; i += 2) {
        const index = changes[i];
        const value = changes[i + 1];
        const set = own ? (initialSets ? initialSets[index] : previous[index].set) : undefined;
        const packed = Array.isArray(value);
        const mon = packed ? unpackMon(value, state[index] ??= new Array(columns.length), own, set, undefined, 0) : value;
        if (own && !packed) mon.set = set;
        current[index] = mon;
    }
    return current;
}

let preview;
const moveChoices = ['move 1', 'move 2', 'move 3', 'move 4'];
const megaChoices = moveChoices.map(choice => `${choice} mega`);
const switchChoices = ['switch 1', 'switch 2', 'switch 3', 'switch 4', 'switch 5', 'switch 6'];
const previewLegal = () => {
    const rows = [];
    for (let a = 0; a < 6; ++a) for (let b = 0; b < 6; ++b) for (let c = 0; c < 6; ++c) {
        if (a !== b && a !== c && b !== c) {
            rows.push({id: rows.length + 14, kind: 'preview', picks: [a, b, c],
                choice: `team ${a + 1},${b + 1},${c + 1}`});
        }
    }
    return rows;
};
function unpackLegal(rows) {
    if (rows === 1) return preview ??= previewLegal();
    for (let i = 0; i < rows.length; i++) {
        const [id, slot, name, extra, revive] = rows[i];
        rows[i] = revive === undefined
            ? {id, kind: 'move', slot, move: name, mega: extra,
                choice: (extra ? megaChoices : moveChoices)[slot] ?? `move ${slot + 1}${extra ? ' mega' : ''}`}
            : {id, kind: 'switch', slot, species: name, party_slot: extra, revive,
                choice: switchChoices[extra] ?? `switch ${extra + 1}`};
    }
    return rows;
}

const empty = {};
function packedView(base, patch, own, opponent, history) {
    return {
        format: patch.format ?? base.format,
        turn: patch.turn ?? base.turn,
        side: patch.side ?? base.side,
        phase: patch.phase ?? base.phase,
        own, opponent,
        legal: patch.legal ?? base.legal,
        weather: patch.weather ?? base.weather,
        terrain: patch.terrain ?? base.terrain,
        pseudo: patch.pseudo ?? base.pseudo,
        weather_since: patch.weather_since ?? base.weather_since,
        terrain_since: patch.terrain_since ?? base.terrain_since,
        conditions: patch.conditions ?? base.conditions,
        mega: patch.mega ?? base.mega,
        history,
        faints: patch.faints ?? base.faints,
        ended: patch.ended ?? base.ended,
        truncated: patch.truncated ?? base.truncated,
    };
}

function expandView([fields, own, opponent, history], previous, initialSets, packed, state, sharedOwnSlots, sharedPublicSlots) {
    if (packed && fields.legal !== undefined) fields.legal = unpackLegal(fields.legal);
    const ownSlots = sharedOwnSlots ?? slots(own, previous?.own, state[0], true, initialSets);
    const opponentSlots = sharedPublicSlots ?? slots(opponent, previous?.opponent, state[1]);
    const past = previous?.history ?? [];
    let current = past;
    if (history) {
        current = past.slice(history[0]);
        for (let i = 1; i < history.length; i++) {
            const event = history[i];
            current.push(Array.isArray(event) ? {
                turn: event[0], side: event[1], move: event[2], actor: event[3], species: event[4], order: event[5],
            } : event);
        }
    }
    if (packed) return packedView(previous ?? fields, fields, ownSlots, opponentSlots, current);
    return Object.assign({}, previous, fields, {own: ownSlots, opponent: opponentSlots, history: current});
}
