use super::config::{decay_factor, representable_f32, Activation, Config, Initialization, Loss, Optimizer};
use super::{model_error, Backend};
use candle_core::{Device, Tensor, Var};
use candle_nn::{Linear, Module};
use serde::{Deserialize, Serialize};

type Result<T> = std::result::Result<T, candle_core::Error>;

pub(super) fn device(backend: Backend) -> Result<Device> {
    match backend {
        Backend::Cpu => Ok(Device::Cpu),
        Backend::Cuda => Device::new_cuda(0),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Row {
    pub x: Vec<f32>,
    pub y: f32,
    pub index: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Projection {
    coefficients: Vec<f32>,
    phases: Vec<f32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Standardization {
    mean: Vec<f32>,
    inverse_deviation: Vec<f32>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Parameter {
    values: Vec<f32>,
    first_moment: Vec<f32>,
    second_moment: Vec<f32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ModelState {
    params: Vec<Parameter>,
    standardization: Standardization,
    pub optimizer_step: u64,
}

pub(super) struct Fit {
    pub state: ModelState,
    pub rng: u64,
    pub loss: f32,
    pub layer_changed: Vec<bool>,
}

pub(super) struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn uniform(&mut self) -> f64 {
        ((self.next() >> 11) as f64 + 0.5) / 9_007_199_254_740_992.0
    }

    fn normal(&mut self) -> f64 {
        (-2.0 * self.uniform().ln()).sqrt() * (std::f64::consts::TAU * self.uniform()).cos()
    }

    fn shuffle(&mut self, values: &mut [usize]) {
        for end in (1..values.len()).rev() {
            values.swap(end, (self.next() % (end as u64 + 1)) as usize);
        }
    }
}

impl Projection {
    pub fn new(config: &Config, rng: &mut Rng) -> crate::error::Result<Self> {
        let count = config.features.checked_mul(config.rff)
            .ok_or_else(|| model_error("RFF matrix dimensions overflow"))?;
        let mut result = Self::default();
        result.coefficients.try_reserve_exact(count)
            .and_then(|_| result.phases.try_reserve_exact(config.rff))
            .map_err(|_| model_error("cannot allocate the approved RFF projection"))?;
        let stddev = (2.0 * config.gamma).sqrt();
        for _ in 0..count {
            let sample = stddev * rng.normal();
            if !representable_f32(sample) {
                return Err(model_error("RFF coefficient exceeds F32 precision"));
            }
            result.coefficients.push(sample as f32);
        }
        result.phases.extend((0..config.rff).map(|_| (std::f64::consts::TAU * rng.uniform()) as f32));
        Ok(result)
    }

    pub fn is_empty(&self) -> bool {
        self.coefficients.is_empty() && self.phases.is_empty()
    }

    pub fn valid(&self, config: &Config) -> bool {
        config.features.checked_mul(config.rff).is_some_and(|n| finite_vector(&self.coefficients, n))
            && finite_vector(&self.phases, config.rff)
    }
}

fn finite_vector(values: &[f32], size: usize) -> bool {
    values.len() == size && values.iter().all(|n| n.is_finite())
}

impl Standardization {
    fn fit(config: &Config, rows: &[Row]) -> Self {
        let mut mean = vec![0.0; config.features];
        let mut m2 = vec![0.0; config.features];
        if config.standardize {
            for (index, row) in rows.iter().enumerate() {
                for (column, x) in row.x.iter().copied().map(f64::from).enumerate() {
                    let delta = x - mean[column];
                    mean[column] += delta / (index + 1) as f64;
                    m2[column] += delta * (x - mean[column]);
                }
            }
        }

        Self {
            mean: mean.into_iter().map(|n| n as f32).collect(),
            inverse_deviation: m2
                .into_iter()
                .map(|sum| {
                    let stddev = (sum / rows.len() as f64).sqrt();
                    if stddev > 1e-8 {
                        stddev.recip() as f32
                    } else {
                        1.0
                    }
                })
                .collect(),
        }
    }

    fn valid(&self, features: usize) -> bool {
        finite_vector(&self.mean, features)
            && finite_vector(&self.inverse_deviation, features)
            && self.inverse_deviation.iter().all(|n| *n > 0.0)
    }
}

impl Parameter {
    fn new(values: Vec<f32>, config: &Config) -> Self {
        let first_moment = if config.optimizer == Optimizer::AdamW || config.momentum != 0.0 {
            vec![0.0; values.len()]
        } else {
            Vec::new()
        };
        let second_moment = if config.optimizer == Optimizer::AdamW {
            vec![0.0; values.len()]
        } else {
            Vec::new()
        };
        Self {
            values,
            first_moment,
            second_moment,
        }
    }
}

impl ModelState {
    pub fn valid(&self, config: &Config) -> bool {
        let sizes = config
            .dimensions()
            .flat_map(|(input, output)| [input * output, output]);
        self.params.len() == (config.layers.len() + 1) * 2
            && self.optimizer_step > 0
            && self.standardization.valid(config.features)
            && self.params.iter().zip(sizes).all(|(parameter, size)| {
                let first = config.optimizer == Optimizer::AdamW || config.momentum != 0.0;
                let second = config.optimizer == Optimizer::AdamW;
                finite_vector(&parameter.values, size)
                    && finite_vector(&parameter.first_moment, if first { size } else { 0 })
                    && finite_vector(&parameter.second_moment, if second { size } else { 0 })
                    && parameter.second_moment.iter().all(|n| *n >= 0.0)
            })
    }
}

fn initialize(config: &Config, rows: &[Row], rng: &mut Rng) -> ModelState {
    let mut params = Vec::new();
    for (input, output) in config.dimensions() {
        let limit = match config.initialization {
            Initialization::Zero => 0.0,
            Initialization::Xavier => (6.0 / (input + output) as f64).sqrt(),
            Initialization::He => (6.0 / input as f64).sqrt(),
        };
        let weights = (0..input * output)
            .map(|_| ((2.0 * rng.uniform() - 1.0) * limit) as f32)
            .collect();
        params.push(Parameter::new(weights, config));
        params.push(Parameter::new(vec![0.0; output], config));
    }
    ModelState {
        params,
        standardization: Standardization::fit(config, rows),
        optimizer_step: 0,
    }
}

fn activate(tensor: Tensor, activation: Activation) -> Result<Tensor> {
    match activation {
        Activation::Linear => Ok(tensor),
        Activation::Relu => tensor.relu(),
        Activation::Tanh => tensor.tanh(),
        Activation::Sigmoid => candle_nn::ops::sigmoid(&tensor),
    }
}

struct Transform {
    mean: Tensor,
    inverse_deviation: Tensor,
    projection: Option<(Tensor, Tensor, f64)>,
}

impl Transform {
    fn new(
        config: &Config,
        standardization: &Standardization,
        rff: &Projection,
        device: &Device,
    ) -> Result<Self> {
        let projection = if config.rff == 0 {
            None
        } else {
            Some((
                Tensor::from_slice(&rff.coefficients, (config.features, config.rff), device)?,
                Tensor::new(rff.phases.as_slice(), device)?,
                (2.0 / config.rff as f64).sqrt(),
            ))
        };
        Ok(Self {
            mean: Tensor::new(standardization.mean.as_slice(), device)?,
            inverse_deviation: Tensor::new(standardization.inverse_deviation.as_slice(), device)?,
            projection,
        })
    }

    fn apply(&self, input: Tensor) -> Result<Tensor> {
        let input = input
            .broadcast_sub(&self.mean)?
            .broadcast_mul(&self.inverse_deviation)?;
        match &self.projection {
            Some((projection, phases, scale)) => input
                .matmul(projection)?
                .broadcast_add(phases)?
                .cos()?
                .affine(*scale, 0.0),
            None => Ok(input),
        }
    }
}

struct Network {
    layers: Vec<Linear>,
    activations: Vec<Activation>,
    output: Activation,
}

impl Network {
    fn new(config: &Config, parameters: &[Tensor]) -> Result<Self> {
        let layers = config
            .dimensions()
            .zip(parameters.chunks_exact(2))
            .map(|((input, output), pair)| {
                Ok(Linear::new(
                    pair[0].reshape((output, input))?,
                    Some(pair[1].clone()),
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            layers,
            activations: config
                .layers
                .iter()
                .map(|(_, activation)| *activation)
                .collect(),
            output: config.output,
        })
    }

    fn logits(&self, input: Tensor) -> Result<Tensor> {
        let mut x = input;
        for (layer, activation) in self.layers.iter().zip(&self.activations) {
            x = activate(layer.forward(&x)?, *activation)?;
        }
        self.layers
            .last()
            .expect("network always has an output layer")
            .forward(&x)?
            .squeeze(1)
    }

    fn predict(&self, input: Tensor) -> Result<Tensor> {
        activate(self.logits(input)?, self.output)
    }
}

pub(super) struct Inference {
    device: Device,
    transform: Transform,
    network: Network,
}

impl Inference {
    pub fn new(
        config: &Config,
        state: &ModelState,
        projection: &Projection,
        device: Device,
    ) -> Result<Self> {
        let params = state
            .params
            .iter()
            .map(|p| Tensor::new(p.values.as_slice(), &device))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            transform: Transform::new(config, &state.standardization, projection, &device)?,
            network: Network::new(config, &params)?,
            device,
        })
    }

    pub fn predict(&self, values: &[f32]) -> Result<f32> {
        let input = Tensor::from_slice(values, (1, values.len()), &self.device)?;
        self.network
            .predict(self.transform.apply(input)?)?
            .squeeze(0)?
            .to_scalar::<f32>()
    }
}

struct TrainParameter {
    value: Var,
    first: Option<Tensor>,
    second: Option<Tensor>,
}

impl TrainParameter {
    fn import(state: &Parameter, device: &Device) -> Result<Self> {
        let tensor = |values: &[f32]| -> Result<Option<Tensor>> {
            if values.is_empty() {
                Ok(None)
            } else {
                Ok(Some(Tensor::new(values, device)?))
            }
        };
        Ok(Self {
            value: Var::new(state.values.as_slice(), device)?,
            first: tensor(&state.first_moment)?,
            second: tensor(&state.second_moment)?,
        })
    }

    fn export(&self) -> Result<Parameter> {
        let values = |tensor: Option<&Tensor>| -> Result<Vec<f32>> {
            match tensor {
                Some(tensor) => tensor.to_vec1::<f32>(),
                None => Ok(Vec::new()),
            }
        };
        Ok(Parameter {
            values: self.value.to_vec1::<f32>()?,
            first_moment: values(self.first.as_ref())?,
            second_moment: values(self.second.as_ref())?,
        })
    }

    // Candle's AdamW state is private. Keep tensor-valued moments here so a worker can
    // checkpoint the full update exactly. Gradients always come from Candle backward().
    fn step(&mut self, config: &Config, gradient: &Tensor, step: u64, weight: bool) -> Result<()> {
        let lr = config.learning_rate / (1.0 + config.learning_rate_decay * (step - 1) as f64);
        if (lr == 0.0 && config.learning_rate > 0.0) || !representable_f32(lr) {
            candle_core::bail!("scheduled learning rate exceeds F32 precision");
        }
        let decay = if weight {
            decay_factor(lr, config.weight_decay)
                .ok_or_else(|| candle_core::Error::Msg("scheduled AdamW decay exceeds F32 precision".into()))?
        } else {
            1.0
        };
        let gradient = gradient.detach();
        let update = match config.optimizer {
            Optimizer::Sgd => {
                if let Some(previous) = self.first.as_mut() {
                    *previous = (&previous.affine(config.momentum, 0.0)? + &gradient)?;
                    previous.clone()
                } else {
                    gradient
                }
            }
            Optimizer::AdamW => {
                let first = self.first.as_mut().expect("AdamW first moment");
                let second = self.second.as_mut().expect("AdamW second moment");
                *first = (&first.affine(config.beta1, 0.0)?
                    + &gradient.affine(1.0 - config.beta1, 0.0)?)?;
                *second = (&second.affine(config.beta2, 0.0)?
                    + &gradient.sqr()?.affine(1.0 - config.beta2, 0.0)?)?;
                let first_hat =
                    first.affine((1.0 - config.beta1.powf(step as f64)).recip(), 0.0)?;
                let second_hat =
                    second.affine((1.0 - config.beta2.powf(step as f64)).recip(), 0.0)?;
                (&first_hat / &second_hat.sqrt()?.affine(1.0, config.epsilon)?)?
            }
        };
        let old = self.value.detach();
        self.value
            .set(&(&old.affine(decay, 0.0)? - &update.affine(lr, 0.0)?)?)
    }
}

fn train_loss(
    config: &Config,
    network: &Network,
    input: Tensor,
    target: &Tensor,
) -> Result<Tensor> {
    let logits = network.logits(input)?;
    if config.loss == Loss::BinaryCrossEntropy {
        // log(1 + exp(signed)) with a non-positive exponent in either branch.
        let signed = (&logits * &target.affine(-2.0, 1.0)?)?;
        let positive = signed.ge(0.0_f32)?;
        let exponent = positive.where_cond(&signed.neg()?, &signed)?;
        let offset = positive.where_cond(&signed, &signed.zeros_like()?)?;
        return &offset + &exponent.exp()?.affine(1.0, 1.0)?.log()?;
    }
    let error = (&activate(logits, config.output)? - target)?;
    match config.loss {
        Loss::Mse => error.sqr(),
        Loss::Huber => {
            let abs = error.abs()?;
            let quadratic = abs.clamp(0.0_f32, config.huber_delta as f32)?;
            let linear = (&abs - &quadratic)?;
            &quadratic.sqr()?.affine(0.5, 0.0)? + &linear.affine(config.huber_delta, 0.0)?
        }
        Loss::BinaryCrossEntropy => unreachable!(),
    }
}

pub(super) fn fit(
    config: &Config,
    base: Option<&ModelState>,
    projection: &Projection,
    rows: &[Row],
    seed: u64,
) -> crate::error::Result<Fit> {
    // Test-only deterministic fault point on the existing trainer thread. The
    // block/fail control is attached to the specific component instance under
    // test, so ordinary tests are never affected.
    #[cfg(test)]
    if let Some(control) = &config.test_fit {
        if control.enter() {
            return Err(model_error("Candle training failed: injected deterministic test failure"));
        }
    }
    let graph = || -> Result<Fit> {
        let device = device(config.backend)?;
        let mut rng = Rng(seed);
        let start = base
            .cloned()
            .unwrap_or_else(|| initialize(config, rows, &mut rng));
        let transform = Transform::new(config, &start.standardization, projection, &device)?;
        let mut parameters = start
            .params
            .iter()
            .map(|p| TrainParameter::import(p, &device))
            .collect::<Result<Vec<_>>>()?;
        let weight_tensors: Vec<_> = parameters
            .iter()
            .map(|p| p.value.as_tensor().clone())
            .collect();
        let mut order: Vec<_> = (0..rows.len()).collect();
        let mut steps = start.optimizer_step;
        let mut last_loss = 0.0;
        for _ in 0..config.epochs {
            if config.epochs > 1 {
                rng.shuffle(&mut order);
            }
            for batch in order.chunks(config.batch) {
                let network = Network::new(config, &weight_tensors)?;
                let mut input: Vec<f32> = Vec::with_capacity(batch.len() * config.features);
                let mut target = Vec::with_capacity(batch.len());
                let mut importance = Vec::with_capacity(batch.len());
                let latest = rows.last().expect("nonempty training data").index;
                for i in batch {
                    let row = &rows[*i];
                    input.extend_from_slice(&row.x);
                    target.push(row.y);
                    importance.push(
                        config
                            .forgetting
                            .powf(latest.saturating_sub(row.index) as f64)
                            as f32,
                    );
                }
                let mut total: f32 = importance.iter().sum();
                if total == 0.0 && config.forgetting == 0.0 {
                    // Explicit zero gives weight only to the latest training label.
                    continue;
                }
                if !(f64::from(total).recip() as f32).is_finite() {
                    // These weights are normalized within this batch. Remove their
                    // common factor when its F32 reciprocal is no longer representable.
                    let newest = batch.iter().map(|&i| rows[i].index).max().expect("nonempty batch");
                    for (w, &i) in importance.iter_mut().zip(batch) {
                        *w = config.forgetting.powf((newest - rows[i].index) as f64) as f32;
                    }
                    total = importance.iter().sum();
                }
                let input = transform.apply(Tensor::from_vec(
                    input,
                    (batch.len(), config.features),
                    &device,
                )?)?;
                let target = Tensor::from_vec(target, batch.len(), &device)?;
                let importance = Tensor::from_vec(importance, batch.len(), &device)?;
                let loss = train_loss(config, &network, input, &target)?;
                let mut loss = (&loss * &importance)?
                    .sum_all()?
                    .affine(f64::from(total).recip(), 0.0)?;
                for weight in weight_tensors.iter().step_by(2) {
                    if config.l1 != 0.0 {
                        loss = (&loss + &weight.abs()?.sum_all()?.affine(config.l1, 0.0)?)?;
                    }
                    if config.l2 != 0.0 {
                        loss = (&loss + &weight.sqr()?.sum_all()?.affine(config.l2 * 0.5, 0.0)?)?;
                    }
                }
                last_loss = loss.to_scalar::<f32>()?;
                if !last_loss.is_finite() {
                    candle_core::bail!("non-finite loss");
                }
                let gradients = loss.backward()?;
                steps = steps
                    .checked_add(1)
                    .ok_or_else(|| candle_core::Error::Msg("optimizer step overflow".into()))?;
                for (index, parameter) in parameters.iter_mut().enumerate() {
                    let gradient = gradients.get(parameter.value.as_tensor()).ok_or_else(|| {
                        candle_core::Error::Msg("trainable layer has no gradient".into())
                    })?;
                    parameter.step(config, gradient, steps, index % 2 == 0)?;
                }
            }
        }
        let params = parameters
            .iter()
            .map(TrainParameter::export)
            .collect::<Result<Vec<_>>>()?;
        let layer_changed = params
            .chunks_exact(2)
            .zip(start.params.chunks_exact(2))
            .map(|(after, before)| {
                after[0].values != before[0].values || after[1].values != before[1].values
            })
            .collect();
        let state = ModelState {
            params,
            standardization: start.standardization,
            optimizer_step: steps,
        };
        if !state.valid(config) {
            candle_core::bail!("non-finite trainable parameters, optimizer or standardization");
        }
        Ok(Fit {
            state,
            rng: rng.0,
            loss: last_loss,
            layer_changed,
        })
    };
    graph().map_err(|error| model_error(format!("Candle training failed: {error}")))
}
