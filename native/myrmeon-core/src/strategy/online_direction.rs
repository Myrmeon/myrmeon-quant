//! Online two-state Markov model. Each observed price labels the preceding
//! move's prediction, then the updated counts predict the next move.
//! Unchanged prices are non-up moves. Each row starts with a Beta(1,1) prior.
use super::*;

pub(super) struct DirectionFactory;
const SCHEMA: &str = "direction-transition/1";

impl ComponentFactory for DirectionFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        let channels = vec![ChannelKind::Trade, ChannelKind::IndividualTrade, ChannelKind::Observation];
        let mut descriptor = base_descriptor(
            "online.direction_probability",
            "1",
            "myrmeon-core/strategy/online_direction::markov-beta-1-1/v1",
            ComponentUnit::Ratio,
            vec![InputPortSpec {
                name: "in".into(),
                accepted_units: vec![ComponentUnit::Price],
                required: true,
                accepted_channels: channels.clone(),
            }],
            channels,
            3,
            SCHEMA,
        );
        descriptor.parameters_schema = Json::object().set("description", Json::str(
            "No parameters. Predict next price > current given the latest up/non-up move. Beta(1,1) prior per transition row. Trade last_trade_price or observation close. First prediction after three prices."
        ));
        descriptor
    }

    fn create(&self, instance: &ComponentInstance) -> Result<Box<dyn CalculationComponent>> {
        if instance.parameters != Json::object() {
            return Err(EconError::InvalidInput(
                "direction model takes no parameters".into(),
            ));
        }
        let mut descriptor = self.descriptor();
        let mut ports = resolve_ports(instance, &descriptor)?;
        descriptor.update_channels = narrow_channels(&descriptor.update_channels, &ports);
        let port = ports
            .remove("in")
            .ok_or_else(|| EconError::InvalidInput("missing price".into()))?;
        match &port.source {
            InputSource::SourceField { field, .. }
                if field == "close" || field == "last_trade_price" =>
            {
                ()
            }
            _ => {
                return Err(EconError::InvalidInput(
                    "direction model requires a sampled close or trade price".into(),
                ))
            }
        }
        Ok(Box::new(DirectionModel {
            descriptor,
            port,
            id: instance.instance_id.clone(),
            last_price: None,
            last_up: None,
            counts: [0; 4],
        }))
    }
}

struct DirectionModel {
    descriptor: ComponentDescriptor,
    port: ResolvedPort,
    id: String,
    last_price: Option<i128>,
    last_up: Option<bool>,
    // Previous and current directions index the 2x2 sufficient statistics.
    counts: [i64; 4],
}

impl CalculationComponent for DirectionModel {
    fn instance_id(&self) -> &str {
        &self.id
    }
    fn descriptor(&self) -> &ComponentDescriptor {
        &self.descriptor
    }

    fn update(&mut self, input: &ComponentInput<'_>) -> Result<ComponentValue> {
        let event = input.event;
        let unit = ComponentUnit::Ratio;
        let Some(price) = resolve_port(&self.port, event, input.upstream, ComponentUnit::Price)?
        else {
            return Ok(unavailable(event, unit, "no visible price sample"));
        };
        let up = self.last_price.map(|last| price > last);
        let output = if let (Some(previous), Some(current)) = (self.last_up, up) {
            let cell = &mut self.counts[2 * usize::from(previous) + usize::from(current)];
            *cell = cell
                .checked_add(1)
                .ok_or(EconError::InvalidInput("direction count overflow".into()))?;
            let row = 2 * usize::from(current);
            let up_count = i128::from(self.counts[row + 1]);
            let trials = 2 + i128::from(self.counts[row]) + up_count;
            let probability = div_round_half_even((1 + up_count) * SCALE, trials)
                .expect("nonnegative i64 counts fit i128 fixed-point arithmetic");
            ComponentValue::ready(probability, unit, event)
        } else {
            not_ready(event, unit, "awaiting first labeled transition")
        };
        self.last_price = Some(price);
        self.last_up = up;
        Ok(output)
    }

    fn snapshot(&self) -> Json {
        Json::object()
            .set("schema", Json::str(SCHEMA))
            .set(
                "last_price",
                self.last_price.map_or(Json::Null, canonical_int),
            )
            .set("last_up", self.last_up.map_or(Json::Null, Json::Bool))
            .set(
                "counts",
                Json::Array(self.counts.iter().copied().map(Json::int).collect()),
            )
    }

    fn restore(&mut self, state: &Json) -> Result<()> {
        let invalid = || EconError::InvalidInput("invalid direction model checkpoint".into());
        if state.str_field("schema")? != SCHEMA {
            return Err(invalid());
        }
        let price = match state.get("last_price") {
            Some(Json::Null) => None,
            other => Some(parse_canonical_int(other, "last_price")?),
        };
        let up = match state.get("last_up") {
            Some(Json::Null) => None,
            Some(Json::Bool(value)) => Some(*value),
            _ => return Err(invalid()),
        };
        let values = state
            .get("counts")
            .and_then(Json::as_array)
            .ok_or_else(invalid)?;
        if values.len() != 4 {
            return Err(invalid());
        }
        let mut counts = [0; 4];
        for (slot, value) in counts.iter_mut().zip(values) {
            *slot = value.as_i64().filter(|x| *x >= 0).ok_or_else(invalid)?;
        }
        if (up.is_some() && price.is_none()) || (up.is_none() && counts != [0; 4]) {
            return Err(invalid());
        }
        self.last_price = price;
        self.last_up = up;
        self.counts = counts;
        Ok(())
    }
}
