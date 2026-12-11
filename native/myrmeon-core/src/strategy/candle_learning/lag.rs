use crate::component::{
    CalculationComponent, ComponentDescriptor, ComponentFactory, ComponentInput, ComponentInstance,
    ComponentUnit, ComponentValue, FrozenJson, InputPortSpec, InputSource,
};
use crate::error::{EconError, Result};
use crate::fixed::SCALE;
use crate::ids::Digest;
use crate::json::Json;
use crate::market::{ChannelKind, QualityStatus};
use crate::strategy::builtins::{div_round_half_even, field_channels, field_unit, field_value};
use std::collections::VecDeque;

pub(in crate::strategy) struct Factory;

/// Component version 2: the fixed-sized returned ratio is unchanged, but the
/// decision material is now an explicit, versioned, incrementally maintained
/// ordered-window commitment instead of a per-decision serialization of every
/// price in the lag window.
///
/// Checkpoint (`myrmeon-lag-return/2`) keeps the real price sequence and the exact
/// window boundary (absolute logical sequence numbers of the oldest and newest
/// price) so a restore rebuilds the same material. `myrmeon-lag-return/1`
/// checkpoints have no window boundary and are rejected; a plan that references
/// `feature.lag_return@1` is rejected by the registry as an explicit versioned
/// compatibility failure.
const STATE: &str = "myrmeon-lag-return/2";
/// Versioned decision-material schema. The containing document schema
/// (`myrmeon-component-state/1`) and the plan structure are intentionally unchanged;
/// this nested version identifies the material algorithm exactly.
const MATERIAL_SCHEMA: &str = "myrmeon-lag-decision/2";
const MATERIAL_ALGORITHM: &str = "sha256-merkle-ring-v2";
const COMPONENT_IDENTITY: &str = "feature.lag_return@2";

// Domain separation for the verifiable ordered-window commitment. A plain
// rolling/XOR hash is never used as the authoritative identity: the root is a
// SHA-256 Merkle root over leaves keyed by their absolute logical sequence
// number (so order can never be exchanged), combined with the exact window
// boundary (capacity, length, head/tail, generation, blocked) under a separate
// root domain.
const LEAF_DOMAIN: &[u8] = b"myrmeon-core/lag-return/2/leaf";
const EMPTY_LEAF_DOMAIN: &[u8] = b"myrmeon-core/lag-return/2/empty-leaf";
const NODE_DOMAIN: &[u8] = b"myrmeon-core/lag-return/2/node";
const ROOT_DOMAIN: &[u8] = b"myrmeon-core/lag-return/2/window-root";
const LEAF_PREIMAGE_LEN: usize = LEAF_DOMAIN.len() + 8 + 16;
const NODE_PREIMAGE_LEN: usize = NODE_DOMAIN.len() + 32 + 32;

fn invalid() -> EconError {
    EconError::InvalidInput(
        "feature.lag_return requires a positive price and a positive, representable lag".into(),
    )
}

fn invalid_state() -> EconError {
    EconError::InvalidInput(
        "myrmeon-lag-return/2 requires exact positive prices and a proven ordered window boundary".into(),
    )
}

/// Hash of one fixed logical leaf. The absolute logical sequence number binds
/// the exact position/order and makes a leaf immutable for the life of the
/// window; the price binds the content.
fn leaf_digest(sequence: u64, price: i128) -> Digest {
    let mut bytes = [0u8; LEAF_PREIMAGE_LEN];
    bytes[..LEAF_DOMAIN.len()].copy_from_slice(LEAF_DOMAIN);
    bytes[LEAF_DOMAIN.len()..LEAF_DOMAIN.len() + 8].copy_from_slice(&sequence.to_le_bytes());
    bytes[LEAF_DOMAIN.len() + 8..].copy_from_slice(&price.to_le_bytes());
    Digest::of(&bytes)
}

fn empty_leaf_digest() -> Digest {
    Digest::of(EMPTY_LEAF_DOMAIN)
}

/// Ordered binary combine; children cannot be swapped because the concatenation
/// order is fixed and domain separated.
fn node_digest(left: &Digest, right: &Digest) -> Digest {
    let mut bytes = [0u8; NODE_PREIMAGE_LEN];
    bytes[..NODE_DOMAIN.len()].copy_from_slice(NODE_DOMAIN);
    bytes[NODE_DOMAIN.len()..NODE_DOMAIN.len() + 32].copy_from_slice(left.as_bytes());
    bytes[NODE_DOMAIN.len() + 32..].copy_from_slice(right.as_bytes());
    Digest::of(&bytes)
}

/// Canonical Merkle size for a window of `length` prices with `capacity` slots.
/// Only leaf positions `0..capacity` are ever occupied, so the tree needs
/// `next_pow2(capacity)` leaves when the window is full and `next_pow2(length)`
/// leaves while it is warming up (which keeps memory proportional to the real
/// window, not to the declared capacity, and is reproducible from the
/// checkpoint alone).
fn canonical_tree_size(length: usize, capacity: usize) -> usize {
    let occupied = if length >= capacity { capacity } else { length };
    occupied.max(1).next_power_of_two().max(2)
}

/// Fixed-shape, incrementally maintained SHA-256 Merkle tree over the circular
/// window positions. Leaves are not stored: a leaf is recomputed from the real
/// price sequence (`O(1)`) only on the update path. Only internal nodes are
/// retained, so memory stays within the declared `4096 + 128 * lag` bound.
struct MerkleWindow {
    size: usize,
    depth: u32,
    levels: Vec<Vec<Digest>>,
    empty: Vec<Digest>,
}

impl MerkleWindow {
    fn new() -> MerkleWindow {
        let empty = vec![empty_leaf_digest(), node_digest(&empty_leaf_digest(), &empty_leaf_digest())];
        MerkleWindow {
            size: 2,
            depth: 1,
            levels: vec![vec![empty[1]]],
            empty,
        }
    }

    fn ensure_empty(&mut self, level: u32) {
        while self.empty.len() <= level as usize {
            let last = *self.empty.last().expect("empty hash ladder");
            self.empty.push(node_digest(&last, &last));
        }
    }

    fn empty_leaf(&self) -> Digest {
        self.empty[0]
    }

    /// O(1) reset to the canonical empty window; the previous level storage is
    /// dropped without walking it.
    fn reset(&mut self) {
        *self = MerkleWindow::new();
    }

    /// Amortized growth of the padded tree. Positions are appended in order
    /// while the window warms up, so total growth work over a full warm-up is
    /// O(size) and each push keeps the O(log size) update bound.
    fn grow(&mut self) {
        for level in 0..self.depth as usize {
            // An entry at `levels[level]` spans `2^(level+1)` leaves, so a newly
            // appended empty entry is the root of an empty subtree of exactly that
            // size, i.e. `empty[level + 1]` (not `empty[level]`).
            self.ensure_empty(level as u32 + 1);
            let empty = self.empty[level + 1];
            let len = self.levels[level].len();
            self.levels[level].resize(len * 2, empty);
        }
        self.ensure_empty(self.depth);
        let old_root = self.levels[self.depth as usize - 1][0];
        let new_root = node_digest(&old_root, &self.empty[self.depth as usize]);
        self.levels.push(vec![new_root]);
        self.size *= 2;
        self.depth += 1;
    }

    fn ensure_slot(&mut self, slot: usize) {
        while slot >= self.size {
            self.grow();
        }
    }

    fn root(&self) -> Digest {
        self.levels[self.depth as usize - 1][0]
    }
}

struct Lag {
    id: String,
    alias: String,
    field: String,
    descriptor: ComponentDescriptor,
    lag: usize,
    prices: VecDeque<i128>,
    tree: MerkleWindow,
    /// Absolute logical sequence number of the oldest price in the window.
    head: u64,
    /// Absolute logical sequence number of the newest price in the window.
    tail: u64,
    generation: Option<u64>,
    output: Option<ComponentValue>,
    blocked: bool,
    #[cfg(test)]
    counters: LagCounters,
}

/// Test-only instrumentation proving that decision material reads O(1) state and
/// never walks the window, and that a window update walks at most one Merkle
/// path (O(log capacity)). Production uses the same code paths without counters.
#[cfg(test)]
#[derive(Default)]
struct LagCounters {
    decision_materials: std::cell::Cell<u64>,
    /// One per stored leaf read (window-update path only; decision material reads none).
    window_reads: u64,
    leaf_updates: u64,
    node_hashes: u64,
    rebuilds: u64,
}

fn work_budget(lag: usize) -> u64 {
    let depth = (usize::BITS - lag.max(1).saturating_sub(1).leading_zeros()) as u64;
    64 + 4 * depth.max(1)
}

impl ComponentFactory for Factory {
    fn descriptor(&self) -> ComponentDescriptor {
        let channels = vec![
            ChannelKind::Trade,
            ChannelKind::IndividualTrade,
            ChannelKind::Observation,
            ChannelKind::BookSnapshot,
            ChannelKind::BookDelta,
            ChannelKind::PerpMark,
            ChannelKind::PerpIndex,
        ];
        ComponentDescriptor {
            component_id: "feature.lag_return".into(),
            // Explicit new component version: a plan binding the old @1 identity
            // fails closed with "unknown component or version" instead of silently
            // reinterpreting old decision material.
            semantic_version: "2".into(),
            implementation_digest: Digest::of(b"myrmeon-core/strategy/lag-return/exact-v2/merkle-window"),
            parameters_schema: Json::object().set("type", Json::str("object"))
                .set("resource_bounds", Json::str("INSTANCE_DEPENDENT: max_state_bytes = 4096 + 128 * lag"))
                .set(
                    "decision_material",
                    Json::str(
                        "myrmeon-lag-decision/2: sha256 merkle-ring over fixed logical sequence leaves; \
                         per-decision material is O(1), push/evict is O(log lag); \
                         exact prices+boundary stay in the myrmeon-lag-return/2 checkpoint",
                    ),
                )
                .set(
                "properties",
                Json::object().set(
                    "lag",
                    Json::object()
                        .set("type", Json::str("integer"))
                        .set("minimum", Json::int(1))
                        .set("default", Json::int(1)),
                ),
            ),
            input_ports: vec![InputPortSpec {
                name: "in".into(),
                accepted_units: vec![ComponentUnit::Price],
                required: true,
                accepted_channels: channels.clone(),
            }],
            output_unit: ComponentUnit::Ratio,
            output_precision_digits: 8,
            update_channels: channels,
            warmup_samples: 0,
            state_schema_version: STATE.into(),
            restore_policy: "EXACT".into(),
            max_state_bytes: i64::MAX as u64,
            max_work_per_event: 64,
        }
    }

    fn create(&self, instance: &ComponentInstance) -> Result<Box<dyn CalculationComponent>> {
        let params = instance.parameters.as_object().ok_or_else(invalid)?;
        if params.keys().any(|key| key != "lag") {
            return Err(invalid());
        }
        let lag = params
            .get("lag")
            .map_or(Some(1), Json::as_i64)
            .filter(|n| *n > 0)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(invalid)?;
        let [binding] = instance.inputs.as_slice() else {
            return Err(invalid());
        };
        let InputSource::SourceField { alias, field } = &binding.source else {
            return Err(invalid());
        };
        if binding.port != "in" || field_unit(field) != Some(ComponentUnit::Price) {
            return Err(invalid());
        }
        let mut descriptor = self.descriptor();
        descriptor.update_channels = field_channels(field).to_vec();
        descriptor.max_state_bytes = (lag as u64).checked_mul(128)
            .and_then(|bytes| bytes.checked_add(4_096)).filter(|bytes| i64::try_from(*bytes).is_ok())
            .ok_or_else(invalid)?;
        descriptor.max_work_per_event = work_budget(lag);
        Ok(Box::new(Lag {
            id: instance.instance_id.clone(),
            alias: alias.clone(),
            field: field.clone(),
            descriptor,
            lag,
            prices: VecDeque::new(),
            tree: MerkleWindow::new(),
            head: 0,
            tail: 0,
            generation: None,
            output: None,
            blocked: false,
            #[cfg(test)]
            counters: LagCounters::default(),
        }))
    }
}

impl Lag {
    fn state_header(&self) -> Json {
        Json::object()
            .set("schema", Json::str(STATE))
            .set(
                "generation",
                self.generation
                    .map_or(Json::Null, |generation| Json::str(generation.to_string())),
            )
            .set("blocked", Json::Bool(self.blocked))
            .set(
                "output",
                self.output
                    .as_ref()
                    .map_or(Json::Null, ComponentValue::to_json),
            )
    }

    /// Exact window boundary as it appears in both the material and the
    /// checkpoint. `None` means the empty canonical window.
    fn boundary_json(&self) -> (Json, Json) {
        if self.prices.is_empty() {
            (Json::Null, Json::Null)
        } else {
            (
                Json::str(self.head.to_string()),
                Json::str(self.tail.to_string()),
            )
        }
    }

    /// The absolute logical sequence number and price occupying `slot`, if any.
    ///
    /// The window invariant is `length < lag => head == 0` (a reset restores the
    /// canonical boundary), so the position mapping is unambiguous: while the
    /// window warms up the occupied slots are exactly `0..length`; once full the
    /// occupied slots are exactly the residues `0..lag` of `head..=tail`.
    fn slot_price(&self, slot: usize) -> Option<(u64, i128)> {
        let length = self.prices.len();
        if length == 0 || slot >= self.lag {
            return None;
        }
        let head_mod = (self.head % self.lag as u64) as usize;
        let offset = if slot >= head_mod {
            slot - head_mod
        } else {
            slot + self.lag - head_mod
        };
        if offset < length {
            Some((self.head + offset as u64, self.prices[offset]))
        } else {
            None
        }
    }

    /// Leaf digest of one tree slot. Tree maintenance reads a bounded number of
    /// leaves; the per-decision material never calls this.
    fn leaf_at_slot(&mut self, slot: usize) -> Digest {
        #[cfg(test)]
        {
            self.counters.window_reads += 1;
        }
        match self.slot_price(slot) {
            Some((sequence, price)) => leaf_digest(sequence, price),
            None => self.tree.empty_leaf(),
        }
    }

    /// Recompute one leaf-to-root Merkle path after the real window changed.
    /// Exactly one leaf changes per event: while warming up the appended slot is
    /// new, and while sliding the appended absolute sequence number lands on the
    /// slot of the evicted oldest element, so a single path update suffices.
    fn store_leaf(&mut self, slot: usize) {
        #[cfg(test)]
        {
            self.counters.leaf_updates += 1;
        }
        let leaf = self.leaf_at_slot(slot);
        let sibling = self.leaf_at_slot(slot ^ 1);
        self.tree.ensure_slot(slot);
        #[cfg(test)]
        {
            self.counters.node_hashes += self.tree.depth as u64;
        }
        let (mut left, mut right) = if slot & 1 == 0 {
            (leaf, sibling)
        } else {
            (sibling, leaf)
        };
        let mut index = slot >> 1;
        self.tree.levels[0][index] = node_digest(&left, &right);
        for level in 1..self.tree.depth as usize {
            let child = index;
            let child_digest = self.tree.levels[level - 1][child];
            let sibling_digest = self.tree.levels[level - 1][child ^ 1];
            (left, right) = if child & 1 == 0 {
                (child_digest, sibling_digest)
            } else {
                (sibling_digest, child_digest)
            };
            index = child >> 1;
            self.tree.levels[level][index] = node_digest(&left, &right);
        }
    }

    /// Canonical boundary-preserving reset: the next price starts a fresh
    /// window at absolute sequence number 0 and the material is the same as a
    /// never-used component with the same generation. That makes a gap/reset
    /// replayable instead of history dependent.
    fn clear_window(&mut self) {
        self.prices.clear();
        self.tree.reset();
        self.head = 0;
        self.tail = 0;
    }

    /// Independent-of-incremental-state root: SHA-256 Merkle root over the
    /// ordered window content plus the exact boundary. This is the authoritative
    /// decision-material identity; `O(1)` to read (the tree root is cached).
    fn material_root(&self) -> Digest {
        let length = self.prices.len();
        let mut bytes = Vec::with_capacity(ROOT_DOMAIN.len() + 8 * 7 + 32);
        bytes.extend_from_slice(ROOT_DOMAIN);
        bytes.extend_from_slice(&(self.lag as u64).to_le_bytes());
        bytes.extend_from_slice(&(length as u64).to_le_bytes());
        if length > 0 {
            bytes.extend_from_slice(&self.head.to_le_bytes());
            bytes.extend_from_slice(&self.tail.to_le_bytes());
        }
        match self.generation {
            Some(generation) => {
                bytes.push(1);
                bytes.extend_from_slice(&generation.to_le_bytes());
            }
            None => bytes.push(0),
        }
        bytes.push(u8::from(self.blocked));
        bytes.extend_from_slice(self.tree.root().as_bytes());
        Digest::of(&bytes)
    }

    /// Rebuild the Merkle tree from the real checkpointed price sequence and
    /// boundary. This is `O(canonical tree size)` hashing at restore time only;
    /// it is never on the per-decision path. It produces exactly the root that
    /// the incremental update path had before the checkpoint was taken.
    fn rebuild_tree(&mut self) {
        #[cfg(test)]
        {
            self.counters.rebuilds += 1;
        }
        let size = canonical_tree_size(self.prices.len(), self.lag);
        let mut tree = MerkleWindow::new();
        while tree.size < size {
            tree.grow();
        }
        for level in 0..tree.depth as usize {
            for index in 0..tree.levels[level].len() {
                let digest = if level == 0 {
                    let left = self.leaf_at_slot(index * 2);
                    let right = self.leaf_at_slot(index * 2 + 1);
                    node_digest(&left, &right)
                } else {
                    node_digest(
                        &tree.levels[level - 1][index * 2],
                        &tree.levels[level - 1][index * 2 + 1],
                    )
                };
                tree.levels[level][index] = digest;
            }
        }
        self.tree = tree;
    }
}

impl CalculationComponent for Lag {
    fn instance_id(&self) -> &str {
        &self.id
    }
    fn descriptor(&self) -> &ComponentDescriptor {
        &self.descriptor
    }

    fn set_dependency_blocked(&mut self, blocked: bool) {
        self.blocked = blocked;
        if blocked {
            self.clear_window();
            self.output = None;
        }
    }

    fn update(&mut self, input: &ComponentInput<'_>) -> Result<ComponentValue> {
        let event = input.event;
        if event.binding.alias != self.alias {
            return Ok(self
                .output
                .clone()
                .unwrap_or_else(|| ComponentValue::not_ready(event, "lag input not visible")));
        }
        if self.generation != Some(event.source_generation)
            || event.continuity.status != QualityStatus::Complete
        {
            self.clear_window();
            self.generation = Some(event.source_generation);
        }
        let output = match field_value(event, &self.field) {
            _ if self.blocked || event.continuity.status != QualityStatus::Complete => {
                ComponentValue::unknown(event, "lag return dependency has a gap")
            }
            Some(price) if price > 0 => {
                let output = if self.prices.len() == self.lag {
                    let previous = self.prices.pop_front().expect("full lag");
                    let ratio = price
                        .checked_sub(previous)
                        .and_then(|diff| diff.checked_mul(SCALE))
                        .and_then(|diff| div_round_half_even(diff, previous));
                    self.head = self
                        .head
                        .checked_add(1)
                        .ok_or(EconError::Overflow("lag window head"))?;
                    self.tail = self
                        .tail
                        .checked_add(1)
                        .ok_or(EconError::Overflow("lag window tail"))?;
                    self.prices.push_back(price);
                    self.store_leaf((self.tail % self.lag as u64) as usize);
                    match ratio {
                        Some(value) => ComponentValue::ready(value, ComponentUnit::Ratio, event),
                        None => ComponentValue::invalid(event, "lag return overflow"),
                    }
                } else {
                    self.tail = if self.prices.is_empty() {
                        0
                    } else {
                        self.tail
                            .checked_add(1)
                            .ok_or(EconError::Overflow("lag window tail"))?
                    };
                    self.prices.push_back(price);
                    self.store_leaf((self.tail % self.lag as u64) as usize);
                    ComponentValue::not_ready(event, "awaiting lagged price")
                };
                output
            }
            _ => {
                self.clear_window();
                ComponentValue::unknown(event, "no positive price for lag return")
            }
        };
        self.output = Some(output.clone());
        Ok(output)
    }

    fn snapshot(&self) -> Json {
        self.freeze_snapshot().materialize()
    }

    fn freeze_snapshot(&self) -> FrozenJson {
        let header = self.state_header().set("output", self.output.as_ref()
            .map_or(Json::Null, ComponentValue::checkpoint_json));
        // Freeze stays a linear copy of the exact prices (task 11 scope); it is
        // not the per-decision material and it materializes no JSON here.
        let prices: Vec<_> = self.prices.iter().copied().collect();
        let (head, tail) = self.boundary_json();
        FrozenJson::new(move || header.clone()
            .set("prices", Json::array(prices.iter()
                .map(|p| Json::str(p.to_string())).collect()))
            .set("head", head.clone())
            .set("tail", tail.clone()))
    }

    /// `O(1)` explicit versioned decision material. No price is serialized or
    /// walked here; the authoritative ordered-window identity is the Merkle root
    /// bound to the exact capacity/length/head/tail/generation/blocked boundary.
    fn decision_state(&self) -> Json {
        #[cfg(test)]
        {
            self.counters.decision_materials.set(self.counters.decision_materials.get() + 1);
        }
        let generation = self
            .generation
            .map_or(Json::Null, |generation| Json::str(generation.to_string()));
        let (head, tail) = self.boundary_json();
        Json::object()
            .set("schema", Json::str(MATERIAL_SCHEMA))
            .set("algorithm", Json::str(MATERIAL_ALGORITHM))
            .set("component", Json::str(COMPONENT_IDENTITY))
            .set("capacity", Json::int(self.lag as i64))
            .set("generation", generation)
            .set("blocked", Json::Bool(self.blocked))
            .set("len", Json::int(self.prices.len() as i64))
            .set("head", head)
            .set("tail", tail)
            .set("root", Json::str(self.material_root().hex()))
            .set("output", self.output.as_ref().map_or(Json::Null, ComponentValue::to_json))
    }

    fn restore(&mut self, state: &Json) -> Result<()> {
        if state.str_field("schema")? != STATE {
            // Explicit versioned compatibility failure: myrmeon-lag-return/1 has no
            // ordered window boundary, so its decision material cannot be
            // reproduced; full price replay or a fresh initialized component is
            // required instead of a silent, history-dependent reinterpretation.
            return Err(EconError::Unsupported(
                "lag state schema myrmeon-lag-return/2 required; myrmeon-lag-return/1 window boundary is unprovable",
            ));
        }
        let prices = state
            .get("prices")
            .and_then(Json::as_array)
            .filter(|prices| prices.len() <= self.lag)
            .ok_or_else(invalid_state)?
            .iter()
            .map(|item| {
                item.as_str()
                    .and_then(|value| value.parse::<i128>().ok())
                    .filter(|value| *value > 0)
                    .ok_or_else(invalid_state)
            })
            .collect::<Result<VecDeque<_>>>()?;
        let generation = match state.get("generation") {
            Some(Json::Null) => None,
            Some(Json::Str(generation)) => Some(generation.parse().map_err(|_| invalid_state())?),
            _ => return Err(invalid_state()),
        };
        let output = match state.get("output") {
            Some(Json::Null) => None,
            Some(value) => Some(ComponentValue::from_json(value)?),
            None => return Err(invalid_state()),
        };
        let (head, tail) = match (state.get("head"), state.get("tail")) {
            (Some(Json::Null), Some(Json::Null)) if prices.is_empty() => (0u64, 0u64),
            (Some(Json::Str(head)), Some(Json::Str(tail))) if !prices.is_empty() => {
                let head: u64 = head.parse().map_err(|_| invalid_state())?;
                let tail: u64 = tail.parse().map_err(|_| invalid_state())?;
                let length = prices.len() as u64;
                let expected_tail = head.checked_add(length - 1).ok_or_else(invalid_state)?;
                if tail != expected_tail {
                    return Err(invalid_state());
                }
                (head, tail)
            }
            _ => return Err(invalid_state()),
        };
        if !prices.is_empty() && prices.len() < self.lag && head != 0 {
            return Err(invalid_state());
        }
        self.blocked = state.bool_field("blocked")?;
        self.prices = prices;
        self.head = head;
        self.tail = tail;
        self.generation = generation;
        self.output = output;
        self.rebuild_tree();
        Ok(())
    }

    fn restored_output(&self) -> Option<&Option<ComponentValue>> {
        Some(&self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{
        CalculationPlan, CompiledPlan, ComponentInput, ComponentInstance, ComponentLimits,
        InputBinding,
    };
    use crate::fixed::Price;
    use crate::ids::{InstrumentId, Product, VenueId};
    use crate::market::{Continuity, MarketPayload, NormalizedMarketEvent, SourceBinding};
    use crate::strategy::builtins;
    use crate::time::{LogicalTime, TimelineId};
    use std::collections::BTreeMap;
    use std::time::Instant;

    const OBSERVATION: &str = "spot";

    fn binding(alias: &str) -> SourceBinding {
        SourceBinding {
            alias: alias.into(),
            venue: VenueId::new("sim").unwrap(),
            product: Product::Spot,
            instrument: InstrumentId::new("BTCUSDT").unwrap(),
            channel: ChannelKind::Observation,
            schema_version: "synthetic-spot/1".into(),
            required_fields: vec!["close".into()],
            required_depth: 0,
            freshness_ns: 4_000,
            authorized_scope: "data:controlled:read".into(),
        }
    }

    fn event_with(
        binding: &SourceBinding,
        generation: u64,
        sequence: u64,
        price: i64,
        status: QualityStatus,
    ) -> NormalizedMarketEvent {
        NormalizedMarketEvent {
            binding: binding.clone(),
            kind: binding.channel,
            schema_version: binding.schema_version.clone(),
            native_occurrence_id: format!("{}-{generation}-{sequence}", binding.alias),
            source_generation: generation,
            source_sequence: sequence,
            occurred_at_ns: Some(sequence as i64 * 10),
            received_at_ns: sequence as i64 * 10,
            available_at_ns: sequence as i64 * 10,
            logical_time: LogicalTime::new(TimelineId::new("lag-r9-test").unwrap(), sequence as i64 * 10),
            provenance: "controlled-lag-regression".into(),
            rules_version: "test/1".into(),
            continuity: Continuity { status, reason: String::new() },
            payload: MarketPayload::Observation {
                close: Price::from_raw(price),
                volume: None,
            },
        }
    }

    fn event(binding: &SourceBinding, generation: u64, sequence: u64, price: i64) -> NormalizedMarketEvent {
        event_with(binding, generation, sequence, price, QualityStatus::Complete)
    }

    fn gap(binding: &SourceBinding, generation: u64, sequence: u64) -> NormalizedMarketEvent {
        event_with(binding, generation, sequence, 0, QualityStatus::Gap)
    }

    fn new_lag(lag: usize) -> Lag {
        let mut descriptor = Factory.descriptor();
        descriptor.max_state_bytes = (lag as u64) * 128 + 4_096;
        descriptor.max_work_per_event = work_budget(lag);
        Lag {
            id: format!("r9-lag-{lag}"),
            alias: OBSERVATION.into(),
            field: "close".into(),
            descriptor,
            lag,
            prices: VecDeque::new(),
            tree: MerkleWindow::new(),
            head: 0,
            tail: 0,
            generation: None,
            output: None,
            blocked: false,
            counters: LagCounters::default(),
        }
    }

    fn update(component: &mut Lag, event: &NormalizedMarketEvent) -> Result<ComponentValue> {
        let upstream = BTreeMap::new();
        component.update(&ComponentInput { event, upstream: &upstream })
    }

    fn feed(component: &mut Lag, binding: &SourceBinding, generation: u64, prices: &[i64]) {
        for (index, price) in prices.iter().enumerate() {
            update(component, &event(binding, generation, index as u64 + 1, *price)).unwrap();
        }
    }

    fn material(component: &Lag) -> Json {
        component.decision_state()
    }

    fn root_hex(document: &Json) -> String {
        document.str_field("root").expect("material root").to_string()
    }

    // ---- Independent full-fold oracle -------------------------------------
    // Recomputes the same commitment from the full real price sequence with a
    // straightforward bottom-up fold, sharing no incremental tree state.

    fn oracle_leaf(sequence: u64, price: i128) -> Digest {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(LEAF_DOMAIN);
        bytes.extend_from_slice(&sequence.to_le_bytes());
        bytes.extend_from_slice(&price.to_le_bytes());
        Digest::of(&bytes)
    }

    fn oracle_node(left: &Digest, right: &Digest) -> Digest {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(NODE_DOMAIN);
        bytes.extend_from_slice(left.as_bytes());
        bytes.extend_from_slice(right.as_bytes());
        Digest::of(&bytes)
    }

    fn oracle_tree_root(capacity: usize, head: u64, prices: &[i128]) -> Digest {
        let size = canonical_tree_size(prices.len(), capacity);
        let mut leaves = vec![empty_leaf_digest(); size];
        for (offset, price) in prices.iter().enumerate() {
            let sequence = head + offset as u64;
            leaves[(sequence % capacity as u64) as usize] = oracle_leaf(sequence, *price);
        }
        while leaves.len() > 1 {
            leaves = leaves
                .chunks(2)
                .map(|pair| oracle_node(&pair[0], &pair[1]))
                .collect();
        }
        leaves[0]
    }

    fn oracle_material_root(
        capacity: usize,
        generation: Option<u64>,
        blocked: bool,
        head: u64,
        prices: &[i128],
    ) -> Digest {
        let tree = oracle_tree_root(capacity, head, prices);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(ROOT_DOMAIN);
        bytes.extend_from_slice(&(capacity as u64).to_le_bytes());
        bytes.extend_from_slice(&(prices.len() as u64).to_le_bytes());
        if !prices.is_empty() {
            bytes.extend_from_slice(&head.to_le_bytes());
            bytes.extend_from_slice(&(head + prices.len() as u64 - 1).to_le_bytes());
        }
        match generation {
            Some(generation) => {
                bytes.push(1);
                bytes.extend_from_slice(&generation.to_le_bytes());
            }
            None => bytes.push(0),
        }
        bytes.push(u8::from(blocked));
        bytes.extend_from_slice(tree.as_bytes());
        Digest::of(&bytes)
    }

    fn window_prices(component: &Lag) -> Vec<i128> {
        component.prices.iter().copied().collect()
    }

    /// Recompute the material root the component must publish from its real
    /// checkpointed content (independent full-fold, no incremental tree).
    fn fold_root(component: &Lag) -> Digest {
        oracle_material_root(
            component.lag,
            component.generation,
            component.blocked,
            component.head,
            &window_prices(component),
        )
    }

    fn assert_material_matches_full_fold(component: &Lag, context: &str) {
        let document = material(component);
        assert_eq!(
            root_hex(&document),
            fold_root(component).hex(),
            "decision material root must equal the independent full fold ({context})"
        );
        assert_eq!(
            document.int_field("len").unwrap(),
            component.prices.len() as i64,
            "material length ({context})"
        );
        if component.prices.is_empty() {
            assert_eq!(document.get("head"), Some(&Json::Null), "empty head ({context})");
            assert_eq!(document.get("tail"), Some(&Json::Null), "empty tail ({context})");
        } else {
            assert_eq!(document.str_field("head").unwrap(), component.head.to_string(), "head ({context})");
            assert_eq!(document.str_field("tail").unwrap(), component.tail.to_string(), "tail ({context})");
        }
    }

    /// The previous @1 decision document, reconstructed from the exact prices.
    /// It is the old oracle for value/decision behavior and for the material size
    /// comparison; it is never traversed by the new decision path.
    fn legacy_decision_state(component: &Lag) -> Json {
        Json::object()
            .set("schema", Json::str("myrmeon-lag-return/1"))
            .set(
                "generation",
                component
                    .generation
                    .map_or(Json::Null, |generation| Json::str(generation.to_string())),
            )
            .set("blocked", Json::Bool(component.blocked))
            .set(
                "output",
                component.output.as_ref().map_or(Json::Null, ComponentValue::to_json),
            )
            .set(
                "prices",
                Json::array(component.prices.iter().map(|p| Json::str(p.to_string())).collect()),
            )
    }

    fn plan(lag: usize, semantic_version: &str) -> CalculationPlan {
        CalculationPlan {
            plan_id: "r9-lag-plan".into(),
            artifact_digest: Digest::ZERO,
            instances: vec![ComponentInstance {
                instance_id: "lag".into(),
                component_id: "feature.lag_return".into(),
                semantic_version: semantic_version.into(),
                parameters: Json::object().set("lag", Json::int(lag as i64)),
                inputs: vec![InputBinding {
                    port: "in".into(),
                    source: InputSource::SourceField {
                        alias: OBSERVATION.into(),
                        field: "close".into(),
                    },
                }],
            }],
            edges: vec![],
            max_nodes: 4,
            max_depth: 4,
        }
    }

    fn compiled_plan(lag: usize) -> CompiledPlan {
        let mut compiled = CompiledPlan::compile(
            &plan(lag, "2"),
            &builtins::registry().unwrap(),
            ComponentLimits::default(),
        )
        .unwrap();
        let spot = binding(OBSERVATION);
        compiled.bind_sources(&BTreeMap::from([(spot.alias.clone(), spot)]));
        compiled
    }

    fn old_api_round_half_even(numerator: i128, denominator: i128) -> Option<i128> {
        if denominator <= 0 {
            return None;
        }
        let quotient = numerator / denominator;
        let remainder = numerator % denominator;
        let twice = remainder.abs().checked_mul(2)?;
        let away = if remainder < 0 { -1 } else { 1 };
        if twice > denominator {
            quotient.checked_add(away)
        } else if twice < denominator {
            Some(quotient)
        } else if quotient % 2 == 0 {
            Some(quotient)
        } else {
            quotient.checked_add(away)
        }
    }

    fn oracle_ratio(price: i128, previous: i128) -> Option<i128> {
        let diff = price.checked_sub(previous)?;
        let scaled = diff.checked_mul(SCALE)?;
        old_api_round_half_even(scaled, previous)
    }

    /// Emit the material measurement line consumed by the evidence harness.
    fn measurement_line(record: &str) {
        println!("R9_T09_MEASUREMENT {record}");
    }

    #[test]
    fn r9_lag_material_is_explicitly_versioned_and_empty_boundary_is_reproducible() {
        let spot = binding(OBSERVATION);
        let mut a = new_lag(4);
        let mut b = new_lag(4);
        update(&mut a, &event(&spot, 1, 1, 100_000_000)).unwrap();
        // Reset both to the canonical empty window via the same controlled events so
        // the comparison is content+boundary based, not history based.
        update(&mut a, &gap(&spot, 1, 2)).unwrap();
        update(&mut b, &event(&spot, 1, 1, 100_000_000)).unwrap();
        update(&mut b, &gap(&spot, 1, 2)).unwrap();
        assert!(a.prices.is_empty() && b.prices.is_empty());

        let material_a = material(&a);
        assert_eq!(material_a.str_field("schema").unwrap(), MATERIAL_SCHEMA);
        assert_eq!(material_a.str_field("algorithm").unwrap(), MATERIAL_ALGORITHM);
        assert_eq!(material_a.str_field("component").unwrap(), COMPONENT_IDENTITY);
        assert_eq!(material_a.int_field("capacity").unwrap(), 4);
        assert_eq!(material_a.str_field("generation").unwrap(), "1");
        assert_eq!(material_a.int_field("len").unwrap(), 0);
        assert!(material_a.get("prices").is_none(), "material must not serialize the window");
        assert_eq!(material_a, material(&b), "same content+boundary must reproduce the same material");
        assert_material_matches_full_fold(&a, "empty after gap");
        let material_bytes = material_a.canonical_bytes().len();
        assert!(material_bytes <= 1_024, "empty material must stay compact, got {material_bytes}");

        // A generation change is part of the boundary: the same empty content
        // under a different generation must not collide.
        update(&mut a, &event(&spot, 2, 1, 100_000_000)).unwrap();
        let generation_two = material(&a);
        assert_ne!(root_hex(&generation_two), root_hex(&material(&b)),
            "generation is part of the material boundary");
        assert_eq!(generation_two.str_field("generation").unwrap(), "2");
        assert_eq!(generation_two.int_field("len").unwrap(), 1);
        assert_material_matches_full_fold(&a, "first price of generation 2");

        // Different window sizes never share the same material identity.
        for lag in [1usize, 2, 3, 8] {
            let mut other = new_lag(lag);
            update(&mut other, &gap(&spot, 1, 1)).unwrap();
            assert_ne!(root_hex(&material(&other)), root_hex(&material(&b)),
                "capacity {lag} must be part of the material boundary");
        }
    }

    #[test]
    fn r9_lag_material_empty_full_and_wrapped_windows_match_the_full_fold() {
        let spot = binding(OBSERVATION);
        let mut component = new_lag(4);
        assert_material_matches_full_fold(&component, "fresh empty");
        assert_eq!(material(&component).int_field("len").unwrap(), 0);

        let prices = [100_000_000i64, 101_000_000, 99_000_000, 100_500_000, 98_000_000, 102_000_000];
        for (index, price) in prices.iter().enumerate() {
            update(&mut component, &event(&spot, 1, index as u64 + 1, *price)).unwrap();
            assert_material_matches_full_fold(&component, &format!("after price {index}"));
            assert_eq!(component.prices.len(), (index + 1).min(4));
        }
        // Wrapped ring: head advanced past zero, all four positions occupied once.
        assert_eq!(component.prices.len(), 4);
        assert_eq!(component.head, 2);
        assert_eq!(component.tail, 5);
        let document = material(&component);
        assert_eq!(document.int_field("len").unwrap(), 4);
        assert_eq!(document.str_field("head").unwrap(), "2");
        assert_eq!(document.str_field("tail").unwrap(), "5");
        assert_eq!(window_prices(&component), vec![99_000_000, 100_500_000, 98_000_000, 102_000_000]);
        // The material never serializes prices, so it stays constant sized.
        assert!(document.canonical_bytes().len() <= 1_024);
    }

    #[test]
    fn r9_lag_material_binds_sequence_not_only_content() {
        let spot = binding(OBSERVATION);
        let mut a = new_lag(3);
        let mut b = new_lag(3);
        let left = [10_000_000i64, 20_000_000, 30_000_000, 40_000_000];
        let right = [10_000_000i64, 20_000_000, 30_000_000, 40_000_000];
        feed(&mut a, &spot, 1, &left);
        feed(&mut b, &spot, 1, &right);
        assert_eq!(material(&a), material(&b), "identical sequence must be identical");

        let mut reordered = new_lag(3);
        feed(&mut reordered, &spot, 1, &[30_000_000, 40_000_000, 10_000_000, 20_000_000]);
        assert_ne!(root_hex(&material(&a)), root_hex(&material(&reordered)),
            "order must be bound: exchanging sequence must change the root");

        let mut swapped_pair = new_lag(3);
        feed(&mut swapped_pair, &spot, 1, &[20_000_000, 10_000_000, 30_000_000, 40_000_000]);
        assert_ne!(root_hex(&material(&a)), root_hex(&material(&swapped_pair)),
            "a single adjacent swap must change the root");

        let mut rotation = new_lag(3);
        feed(&mut rotation, &spot, 1, &[40_000_000, 10_000_000, 20_000_000, 30_000_000]);
        assert_ne!(root_hex(&material(&a)), root_hex(&material(&rotation)),
            "a rotation of the sequence must change the root");

        // Same multiset, same window length, different order: a content-only or
        // order-insensitive hash would collide here, the ordered tree must not.
        let mut same_multiset_a = new_lag(4);
        let mut same_multiset_b = new_lag(4);
        feed(&mut same_multiset_a, &spot, 1, &[10_000_000, 20_000_000, 30_000_000, 40_000_000]);
        feed(&mut same_multiset_b, &spot, 1, &[20_000_000, 10_000_000, 30_000_000, 40_000_000]);
        assert_eq!(
            {
                let mut values = window_prices(&same_multiset_a);
                values.sort_unstable();
                values
            },
            {
                let mut values = window_prices(&same_multiset_b);
                values.sort_unstable();
                values
            },
            "both windows contain the same multiset"
        );
        assert_ne!(root_hex(&material(&same_multiset_a)), root_hex(&material(&same_multiset_b)),
            "identical multiset in a different order must change the ordered root");
        for (component, context) in [(&a, "a"), (&b, "b"), (&reordered, "reordered"),
            (&swapped_pair, "swapped"), (&rotation, "rotation"),
            (&same_multiset_a, "same-multiset-a"), (&same_multiset_b, "same-multiset-b")] {
            assert_material_matches_full_fold(component, context);
        }
    }

    #[test]
    fn r9_lag_material_gap_reset_and_generation_boundary_are_reproducible() {
        let spot = binding(OBSERVATION);
        let mut component = new_lag(4);
        feed(&mut component, &spot, 1, &[100_000_000, 101_000_000, 102_000_000]);
        assert_eq!(component.prices.len(), 3);

        let gap_event = gap(&spot, 1, 4);
        let gap_value = update(&mut component, &gap_event).unwrap();
        assert_eq!(gap_value.state, crate::component::ValueState::Unknown);
        assert!(component.prices.is_empty(), "a gap resets the exact window");
        assert_eq!(component.head, 0);
        assert_eq!(component.tail, 0);
        assert_material_matches_full_fold(&component, "after gap");
        let after_gap = material(&component);

        // A fresh component that reaches the same canonical reset boundary publishes
        // the same ordered-window identity: the root is content+boundary based, not
        // history based. The trailing `output`/header keeps the provenance of the
        // event that produced it, exactly as the old @1 header did, so only the
        // identity root and boundary are compared across different event streams.
        let mut fresh = new_lag(4);
        update(&mut fresh, &gap(&spot, 1, 1)).unwrap();
        let fresh_after_gap = material(&fresh);
        assert_eq!(root_hex(&fresh_after_gap), root_hex(&after_gap));
        assert_eq!(fresh_after_gap.int_field("len").unwrap(), 0);
        assert_eq!(fresh_after_gap.str_field("generation").unwrap(), "1");
        assert!(!fresh_after_gap.bool_field("blocked").unwrap());

        // New generation clears and cannot collide with the old boundary.
        update(&mut component, &event(&spot, 2, 1, 100_000_000)).unwrap();
        let generation_two = material(&component);
        assert_eq!(generation_two.str_field("generation").unwrap(), "2");
        assert_material_matches_full_fold(&component, "after generation change");

        // A dependency block resets the window and binds the exact blocked identity.
        let mut blocked = new_lag(4);
        feed(&mut blocked, &spot, 1, &[100_000_000, 101_000_000]);
        blocked.set_dependency_blocked(true);
        assert!(blocked.prices.is_empty());
        let blocked_material = material(&blocked);
        assert!(blocked_material.bool_field("blocked").unwrap());
        assert_material_matches_full_fold(&blocked, "blocked reset");
        assert_ne!(root_hex(&blocked_material), root_hex(&after_gap),
            "blocked flag is part of the material boundary");
        blocked.set_dependency_blocked(false);
        assert!(!material(&blocked).bool_field("blocked").unwrap());
        assert_eq!(
            root_hex(&material(&blocked)),
            root_hex(&after_gap),
            "an unblocked canonical empty window repeats the same content+boundary identity"
        );
        let blocked_value = update(&mut blocked, &event(&spot, 3, 1, 100_000_000)).unwrap();
        assert_eq!(blocked_value.state, crate::component::ValueState::NotReady);
        assert_material_matches_full_fold(&blocked, "unblocked warmup");
    }

    #[test]
    fn r9_lag_material_restore_reproduces_identity_and_continuation() {
        let spot = binding(OBSERVATION);
        let mut component = new_lag(4);
        let prices = [100_000_000i64, 101_000_000, 102_500_000, 99_500_000, 103_000_000, 104_000_000];
        feed(&mut component, &spot, 1, &prices);
        let expected_prices = window_prices(&component);
        let snapshot = component.snapshot();
        // The checkpoint keeps the exact real prices for the independent full fold.
        assert_eq!(
            snapshot.get("prices").and_then(Json::as_array).map(|values| values.len()),
            Some(expected_prices.len())
        );
        assert_eq!(snapshot.str_field("schema").unwrap(), STATE);
        let material_before = material(&component);

        let mut restored = new_lag(4);
        restored.restore(&snapshot).unwrap();
        assert_eq!(window_prices(&restored), expected_prices);
        assert_eq!(restored.head, component.head);
        assert_eq!(restored.tail, component.tail);
        assert_eq!(material(&restored), material_before,
            "restore must reproduce the exact decision material incl. window boundary");
        assert_material_matches_full_fold(&restored, "restored");

        // Both continue through a full wrap and stay identical at every step.
        let continuation = [105_000_000i64, 106_000_000, 104_500_000];
        for (index, price) in continuation.iter().enumerate() {
            let fact = event(&spot, 1, (prices.len() + index + 1) as u64, *price);
            let expected = update(&mut component, &fact).unwrap();
            let actual = update(&mut restored, &fact).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(material(&restored), material(&component));
            assert_material_matches_full_fold(&restored, "restored continuation");
        }

        // The legacy myrmeon-lag-return/1 checkpoint has no ordered window boundary and
        // is an explicit versioned compatibility failure, not a silent reinterpretation.
        let legacy = Json::object()
            .set("schema", Json::str("myrmeon-lag-return/1"))
            .set("generation", Json::Null)
            .set("blocked", Json::Bool(false))
            .set("output", Json::Null)
            .set("prices", Json::array(vec![Json::str("100000000")]));
        let mut fresh = new_lag(4);
        assert!(matches!(fresh.restore(&legacy), Err(EconError::Unsupported(_))));
        // /2 boundary is mandatory for a non-empty window.
        let missing_boundary = snapshot.clone().set("head", Json::Null).set("tail", Json::Null);
        assert!(fresh.restore(&missing_boundary).is_err());
        // A non-full window without the canonical head boundary is rejected: a
        // partial window can only start at absolute sequence number 0.
        let partial = Json::object()
            .set("schema", Json::str(STATE))
            .set("generation", Json::Null)
            .set("blocked", Json::Bool(false))
            .set("output", Json::Null)
            .set("prices", Json::array(vec![Json::str("100000000"), Json::str("101000000")]))
            .set("head", Json::str("7"))
            .set("tail", Json::str("8"));
        assert!(fresh.restore(&partial).is_err());
    }

    #[test]
    fn r9_lag_material_different_window_sizes_are_bounded_and_distinct() {
        let spot = binding(OBSERVATION);
        let prices: Vec<i64> = (0..40)
            .map(|index| 100_000_000 + (index as i64 % 7) * 500_000 - (index as i64 % 3) * 250_000)
            .collect();
        let mut identities = BTreeMap::new();
        for lag in [1usize, 2, 3, 4, 5, 8, 16, 17, 33] {
            let mut component = new_lag(lag);
            for (index, price) in prices.iter().enumerate() {
                update(&mut component, &event(&spot, 1, index as u64 + 1, *price)).unwrap();
                assert_material_matches_full_fold(&component, &format!("lag {lag} step {index}"));
                let bytes = material(&component).canonical_bytes().len();
                assert!(bytes <= 1_024, "lag {lag} material must stay bounded, got {bytes}");
            }
            let identity = root_hex(&material(&component));
            if let Some(duplicate) = identities.insert(identity.clone(), lag) {
                panic!("window sizes {duplicate} and {lag} share decision material {identity}");
            }
        }
    }

    #[test]
    fn r9_lag_decision_material_does_not_traverse_the_window() {
        let spot = binding(OBSERVATION);
        let mut component = new_lag(1_024);
        let prices: Vec<i64> = (0..1_040)
            .map(|index| 100_000_000 + (index as i64 % 11) * 100_000)
            .collect();
        feed(&mut component, &spot, 1, &prices);
        assert_eq!(component.prices.len(), 1_024);
        assert_eq!(
            component.counters.leaf_updates, 1_040,
            "exactly one leaf path update per event (a sliding push reuses the evicted slot)"
        );

        let reads_before = component.counters.window_reads;
        let leaves_before = component.counters.leaf_updates;
        let decisions = 500u32;
        for _ in 0..decisions {
            let document = material(&component);
            std::hint::black_box(&document);
        }
        assert_eq!(component.counters.decision_materials.get(), decisions as u64);
        assert_eq!(
            component.counters.window_reads, reads_before,
            "decision material must read zero stored leaves (no window traversal)"
        );
        assert_eq!(component.counters.leaf_updates, leaves_before);
        assert_material_matches_full_fold(&component, "after 500 decision materials");

        // Window updates stay O(log capacity): one leaf path of depth+1 node hashes.
        let depth = component.tree.depth as u64;
        assert_eq!(depth, 10, "1024-slot window has depth 10");
        component.counters.node_hashes = 0;
        update(&mut component, &event(&spot, 1, 10_000, 101_000_000)).unwrap();
        assert_eq!(
            component.counters.leaf_updates - leaves_before, 1,
            "a sliding window event updates exactly one Merkle path"
        );
        assert!(
            component.counters.node_hashes <= depth + 1,
            "window event hashed {} nodes for depth {depth}, expected O(log capacity)",
            component.counters.node_hashes
        );
    }

    #[test]
    fn r9_lag_new_component_version_rejects_old_plan_and_keeps_old_plan_bytes() {
        let old_plan_json = Json::object()
            .set("schema", Json::str("myrmeon-calculation-plan/1"))
            .set("plan_id", Json::str("legacy-lag"))
            .set("artifact_digest", Json::str(Digest::ZERO.hex()))
            .set(
                "instances",
                Json::array(vec![Json::object()
                    .set("instance_id", Json::str("lag"))
                    .set("component_id", Json::str("feature.lag_return"))
                    .set("semantic_version", Json::str("1"))
                    .set("parameters", Json::object().set("lag", Json::int(4)))
                    .set(
                        "inputs",
                        Json::array(vec![Json::object()
                            .set("port", Json::str("in"))
                            .set("source", Json::object()
                                .set("kind", Json::str("SOURCE_FIELD"))
                                .set("alias", Json::str(OBSERVATION))
                                .set("field", Json::str("close")))]),
                    )]),
            )
            .set("edges", Json::array(vec![]))
            .set("max_nodes", Json::int(4))
            .set("max_depth", Json::int(4));
        let old_bytes = old_plan_json.canonical_bytes();
        let parsed = CalculationPlan::from_json(&old_plan_json).unwrap();
        assert_eq!(parsed.to_json().canonical_bytes(), old_bytes,
            "old @1 plan documents must round-trip byte-identically");
        assert_eq!(parsed.instances[0].semantic_version, "1");

        // The explicit versioned compatibility boundary: @1 no longer exists.
        let error = CompiledPlan::compile(
            &parsed,
            &builtins::registry().unwrap(),
            ComponentLimits::default(),
        )
        .err()
        .expect("old @1 plan must fail closed");
        assert!(matches!(error, EconError::Unsupported("unknown component or version")),
            "old @1 plan must be an explicit versioned rejection, got {error:?}");
        // The new @2 identity is the registered component version.
        let descriptor = builtins::registry().unwrap().describe("feature.lag_return", "2").unwrap();
        assert_eq!(descriptor.state_schema_version, STATE);
        assert_eq!(descriptor.semantic_version, "2");
        assert!(builtins::registry().unwrap().describe("feature.lag_return", "1").is_none());
    }

    #[test]
    fn r9_lag_plan_decision_document_carries_the_versioned_material() {
        let spot = binding(OBSERVATION);
        let mut compiled = compiled_plan(3);
        for (index, price) in [100_000_000i64, 101_000_000, 99_000_000, 102_000_000]
            .iter().enumerate() {
            compiled.update(&event(&spot, 1, index as u64 + 1, *price)).unwrap();
            let document = compiled.decision_state();
            assert_eq!(document.str_field("schema").unwrap(), "myrmeon-component-state/1");
            let instances = document.get("instances").and_then(Json::as_array).unwrap();
            assert_eq!(instances.len(), 1);
            let state = instances[0].get("state").unwrap();
            assert_eq!(state.str_field("schema").unwrap(), MATERIAL_SCHEMA);
            assert_eq!(state.str_field("algorithm").unwrap(), MATERIAL_ALGORITHM);
            assert!(state.get("prices").is_none(),
                "the plan decision document must not serialize the lag window");
            // The material root equals the direct component's independent full fold.
            let mut direct = new_lag(3);
            for (index, price) in [100_000_000i64, 101_000_000, 99_000_000, 102_000_000]
                .iter().enumerate().take(index + 1) {
                update(&mut direct, &event(&spot, 1, index as u64 + 1, *price)).unwrap();
            }
            assert_material_matches_full_fold(&direct, "plan material");
            assert_eq!(root_hex(state), root_hex(&material(&direct)));
        }
    }

    #[test]
    fn r9_lag_value_and_decision_behavior_match_the_old_oracle() {
        let spot = binding(OBSERVATION);
        let mut component = new_lag(4);
        // Deterministic mixed sequence: positives, zeros, negatives, gaps and two
        // generations. The expected numeric output is recomputed independently.
        let script: Vec<(u64, i64, QualityStatus)> = vec![
            (1, 100_000_000, QualityStatus::Complete),
            (1, 101_000_000, QualityStatus::Complete),
            (1, 0, QualityStatus::Complete),
            (1, 102_000_000, QualityStatus::Complete),
            (1, 103_000_000, QualityStatus::Complete),
            (1, 104_000_000, QualityStatus::Complete),
            (1, 103_000_000, QualityStatus::Complete),
            (1, 0, QualityStatus::Gap),
            (1, 100_000_000, QualityStatus::Complete),
            (1, 100_000_000, QualityStatus::Complete),
            (1, 100_000_002, QualityStatus::Complete),
            (1, 99_999_998, QualityStatus::Complete),
            (1, -5, QualityStatus::Complete),
            (1, 101_000_000, QualityStatus::Complete),
            (2, 200_000_000, QualityStatus::Complete),
            (2, 201_000_000, QualityStatus::Complete),
            (2, 202_000_000, QualityStatus::Complete),
            (2, 203_000_000, QualityStatus::Complete),
            (2, 204_000_000, QualityStatus::Complete),
            (2, 205_000_000, QualityStatus::Complete),
        ];
        // Independent @1 oracle: a plain queue with the documented rules.
        let mut oracle_queue: Vec<i128> = Vec::new();
        let mut oracle_generation: Option<u64> = None;
        let mut oracle_blocked = false;
        for (generation, price, status) in &script {
            let generation = *generation;
            let raw_price = *price;
            let price = raw_price as i128;
            let status = *status;
            if oracle_generation != Some(generation) || status != QualityStatus::Complete {
                oracle_queue.clear();
                oracle_generation = Some(generation);
                oracle_blocked = false;
            }
            let expected: (crate::component::ValueState, Option<i128>) = if oracle_blocked
                || status != QualityStatus::Complete
            {
                (crate::component::ValueState::Unknown, None)
            } else if price > 0 {
                if oracle_queue.len() == 4 {
                    let previous = oracle_queue.remove(0);
                    let ratio = oracle_ratio(price, previous);
                    oracle_queue.push(price);
                    match ratio {
                        Some(value) => (crate::component::ValueState::Ready, Some(value)),
                        None => (crate::component::ValueState::Invalid, None),
                    }
                } else {
                    oracle_queue.push(price);
                    (crate::component::ValueState::NotReady, None)
                }
            } else {
                oracle_queue.clear();
                (crate::component::ValueState::Unknown, None)
            };
            let fact = event_with(&spot, generation, 0, raw_price, status);
            let actual = update(&mut component, &fact).unwrap();
            assert_eq!(actual.state, expected.0, "state for price {price}");
            assert_eq!(actual.numeric, expected.1, "numeric for price {price}");
            let oracle_prices: Vec<i128> = oracle_queue.clone();
            assert_eq!(window_prices(&component), oracle_prices,
                "checkpoint price sequence must stay the exact old behavior");
            assert_material_matches_full_fold(&component, "old-oracle sequence");
            // The new material must not have rewritten the old numeric oracle.
            let legacy = legacy_decision_state(&component);
            assert_eq!(legacy.get("output"), material(&component).get("output"));
        }
    }

    #[test]
    fn r9_lag_material_cost_is_measured_and_bounded() {
        let spot = binding(OBSERVATION);
        const CALLS: usize = 20_000;
        let mut summaries = Vec::new();
        for lag in [1usize, 64, 1_024, 4_096] {
            let mut component = new_lag(lag);
            let prices: Vec<i64> = (0..lag + 8)
                .map(|index| 100_000_000 + (index as i64 % 11) * 100_000)
                .collect();
            feed(&mut component, &spot, 1, &prices);
            assert_material_matches_full_fold(&component, "measurement fixture");

            // Warm up the materializer (allocation of the transient JSON/summary).
            for _ in 0..64 {
                std::hint::black_box(material(&component));
            }
            let mut new_times = Vec::with_capacity(CALLS);
            let mut new_bytes = 0usize;
            for _ in 0..CALLS {
                let start = Instant::now();
                let document = material(&component);
                let elapsed = start.elapsed().as_nanos() as u64;
                new_bytes = document.canonical_bytes().len();
                std::hint::black_box(&document);
                new_times.push(elapsed);
            }
            // Old @1 per-decision material cost on the same exact window.
            let mut old_times = Vec::with_capacity(CALLS);
            let mut old_bytes = 0usize;
            for _ in 0..CALLS {
                let start = Instant::now();
                let document = legacy_decision_state(&component);
                let elapsed = start.elapsed().as_nanos() as u64;
                old_bytes = document.canonical_bytes().len();
                std::hint::black_box(&document);
                old_times.push(elapsed);
            }
            let percentile = |values: &mut Vec<u64>, percent: f64| -> u64 {
                values.sort_unstable();
                let index = ((values.len() as f64 - 1.0) * percent).round() as usize;
                values[index]
            };
            let new_p50 = percentile(&mut new_times, 0.50);
            let new_p95 = percentile(&mut new_times, 0.95);
            let new_p99 = percentile(&mut new_times, 0.99);
            let old_p50 = percentile(&mut old_times, 0.50);
            let record = format!(
                "{{\"lag\":{lag},\"decision_calls\":{CALLS},\"material_bytes\":{new_bytes},\
                 \"legacy_material_bytes\":{old_bytes},\"p50_ns\":{new_p50},\"p95_ns\":{new_p95},\
                 \"p99_ns\":{new_p99},\"legacy_p50_ns\":{old_p50}}}"
            );
            measurement_line(&record);
            assert!(new_bytes <= 1_024, "lag {lag} material bytes {new_bytes} exceed the compact bound");
            assert!(root_hex(&material(&component)).len() == 64);
            assert!(
                component.counters.decision_materials.get() >= CALLS as u64,
                "every measured decision material must go through decision_state"
            );
            summaries.push((lag, new_bytes, new_p50, new_p95, old_p50, old_bytes));
        }
        let (_, small_bytes, small_p50, small_p95, _, _) = summaries[0];
        let (_, large_bytes, large_p50, large_p95, _, legacy_bytes) = *summaries.last().unwrap();
        assert!(large_bytes <= small_bytes + 64,
            "decision material size must not grow with the window ({small_bytes} -> {large_bytes})");
        assert!(small_p50 > 0);
        // Per-material latency must not scale with the window. The bound is a
        // generous multiple plus a fixed microsecond allowance measured on this
        // host; the raw numbers are frozen in the task evidence.
        assert!(
            large_p50 <= small_p50.saturating_mul(8) + 2_000,
            "per-material p50 for lag 4096 ({large_p50}ns) must not scale with window size (lag 1: {small_p50}ns)"
        );
        assert!(
            large_p95 <= small_p95.saturating_mul(8) + 2_000,
            "per-material p95 for lag 4096 ({large_p95}ns) must not scale with window size (lag 1: {small_p95}ns)"
        );
        // The removed traversal is visible as the old material growing with the window.
        assert!(
            legacy_bytes > 30 * large_bytes,
            "old full-window material ({legacy_bytes} bytes) must dwarf the incremental material ({large_bytes} bytes)"
        );
    }
}
