use super::Kernels;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(super) enum Splitter {
    None,
    Plain,
    Gated,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Size {
    Tiny,
    Small,
    Medium,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyDirectory {
    version: u32,
    size: Size,
    splitter: Splitter,
    sha256: String,
    tensors: Vec<Tensor>,
}

#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
pub(super) enum JointModel {
    R48BZS,
    R48BZ,
    R48B,
}

impl JointModel {
    fn name(self) -> &'static str {
        match self {
            Self::R48BZS => "R48BZS",
            Self::R48BZ => "R48BZ",
            Self::R48B => "R48B",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JointDirectory {
    version: u32,
    architecture: JointModel,
    sha256: String,
    tensors: Vec<Tensor>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Format {
    Legacy(LegacyDirectory),
    Joint(JointDirectory),
}

struct Directory {
    sha256: String,
    tensors: Vec<Tensor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tensor {
    name: String,
    shape: Vec<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct Config {
    pub width: usize,
    pub hidden: usize,
    pub head: usize,
    pub drum: usize,
    pub bass: usize,
    pub split: usize,
    pub k: usize,
    pub shared: bool,
    pub splitter: Splitter,
    pub joint: Option<JointModel>,
}

impl Config {
    fn new(size: Size, splitter: Splitter) -> Result<Self, String> {
        if splitter == Splitter::Gated && size != Size::Medium {
            return Err("gated R45 requires Medium".into());
        }
        let (width, hidden, head, drum, bass, split, k) = match size {
            Size::Tiny => (32, 64, 80, 24, 32, 64, 6),
            Size::Small => (48, 96, 112, 32, 48, 80, 8),
            Size::Medium => (
                96,
                120,
                208,
                40,
                64,
                if splitter == Splitter::Gated { 88 } else { 128 },
                17,
            ),
        };
        Ok(Self {
            width,
            hidden,
            head,
            drum,
            bass,
            split,
            k,
            shared: size != Size::Medium,
            splitter,
            joint: None,
        })
    }

    fn joint(model: JointModel) -> Self {
        let (width, hidden, head, k) = match model {
            JointModel::R48BZS => (40, 80, 32, 6),
            JointModel::R48BZ | JointModel::R48B => (64, 104, 48, 16),
        };
        Self {
            width,
            hidden,
            head,
            k,
            shared: model == JointModel::R48BZS,
            joint: Some(model),
            drum: 0,
            bass: 0,
            split: 0,
            splitter: Splitter::None,
        }
    }

    pub fn lookahead(self) -> bool {
        self.joint == Some(JointModel::R48B)
    }

    pub fn outputs(self) -> usize {
        if self.joint.is_none() && self.splitter == Splitter::None {
            4
        } else {
            6
        }
    }
}

pub(super) struct Weights(BTreeMap<String, (Vec<usize>, Vec<f32>)>);

pub(crate) const MAX_DIRECTORY: u64 = 64 << 10;
// Largest shipped layout has <8M parameters plus <0.5M buffer elements.
pub(crate) const MAX_PAYLOAD: u64 = 36 << 20;

impl Directory {
    fn parse(json: &[u8]) -> Result<(Config, Self), String> {
        if json.len() as u64 > MAX_DIRECTORY {
            return Err("oversized native model".into());
        }
        let (config, sha256, tensors) =
            match serde_json::from_slice::<Format>(json).map_err(|e| e.to_string())? {
                Format::Legacy(d) if d.version == 1 => {
                    (Config::new(d.size, d.splitter)?, d.sha256, d.tensors)
                }
                Format::Joint(d) if d.version == 2 => {
                    (Config::joint(d.architecture), d.sha256, d.tensors)
                }
                _ => return Err("unsupported native model directory".into()),
            };
        if tensors.is_empty() || tensors.len() > 256 {
            return Err("invalid native tensor count".into());
        }
        Ok((config, Self { sha256, tensors }))
    }
}

/// Check a catalog entry without reading its payload. Loading checks every
/// tensor name, dimension and value against the selected architecture.
pub(crate) fn bundle_info(
    json: &[u8],
    hash: &str,
    bytes: u64,
) -> Result<(usize, Option<&'static str>), String> {
    let (c, d) = Directory::parse(json)?;
    if hash != d.sha256 {
        return Err("native directory and payload checksums disagree".into());
    }
    let mut total = 0u64;
    for t in d.tensors {
        let len = t
            .shape
            .into_iter()
            .try_fold(4u64, |a, v| a.checked_mul(v as u64));
        total = len
            .and_then(|n| total.checked_add(n))
            .ok_or("native payload size overflow")?;
    }
    if total == 0 || total != bytes || bytes > MAX_PAYLOAD {
        return Err("invalid native payload size".into());
    }
    Ok((c.outputs(), c.joint.map(JointModel::name)))
}

impl Weights {
    pub fn parse(json: &[u8], bytes: &[u8]) -> Result<(Config, Self), String> {
        if bytes.len() as u64 > MAX_PAYLOAD {
            return Err("oversized native model".into());
        }
        let (c, d) = Directory::parse(json)?;
        if format!("{:x}", Sha256::digest(bytes)) != d.sha256 {
            return Err("native payload checksum mismatch".into());
        }
        let mut rest = bytes;
        let mut tensors = BTreeMap::new();
        for Tensor { name, shape } in d.tensors {
            if shape.len() > 4
                || shape.contains(&0)
                || name.is_empty()
                || tensors.contains_key(&name)
            {
                return Err(format!("invalid native tensor {name}"));
            }
            let len = shape
                .iter()
                .try_fold(4usize, |n, &x| n.checked_mul(x))
                .ok_or_else(|| format!("{name} size overflow"))?;
            let (src, tail) = rest
                .split_at_checked(len)
                .ok_or_else(|| format!("truncated {name}"))?;
            rest = tail;
            let values: Vec<_> = src
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_le_bytes)
                .collect();
            if !values.iter().all(|x| x.is_finite()) {
                return Err(format!("non-finite {name}"));
            }
            tensors.insert(name, (shape, values));
        }
        if !rest.is_empty() {
            return Err("trailing native weights".into());
        }
        Ok((c, Self(tensors)))
    }

    pub fn take(&mut self, name: &str, shape: &[usize]) -> Result<Vec<f32>, String> {
        let (actual, data) = self
            .0
            .remove(name)
            .ok_or_else(|| format!("missing {name}"))?;
        if actual != shape {
            return Err(format!("{name} shape {actual:?}, expected {shape:?}"));
        }
        Ok(data)
    }

    pub fn finish(self) -> Result<(), String> {
        if let Some(name) = self.0.keys().next() {
            return Err(format!("unexpected {name}"));
        }
        Ok(())
    }
}

/// PyTorch Linear stores [out,in]. Transpose once for the native kernels.
pub(super) struct Linear {
    weights: Vec<f32>,
    bias: Vec<f32>,
    input: usize,
}

impl Linear {
    pub fn new(
        w: &mut Weights,
        name: &str,
        input: usize,
        output: usize,
        bias: bool,
    ) -> Result<Self, String> {
        let bias = bias.then(|| format!("{name}.bias"));
        Self::load(w, &format!("{name}.weight"), bias.as_deref(), input, output)
    }

    /// Recurrent projections use separate input and hidden weight/bias pairs.
    pub fn from_names(
        w: &mut Weights,
        weight: &str,
        bias: &str,
        input: usize,
        output: usize,
    ) -> Result<Self, String> {
        Self::load(w, weight, Some(bias), input, output)
    }

    fn load(
        w: &mut Weights,
        weight: &str,
        bias: Option<&str>,
        input: usize,
        output: usize,
    ) -> Result<Self, String> {
        let raw = w.take(weight, &[output, input])?;
        let mut weights = vec![0.; raw.len()];
        for (i, row) in weights.chunks_exact_mut(output).enumerate() {
            for (j, v) in row.iter_mut().enumerate() {
                *v = raw[j * input + i];
            }
        }
        let bias = if let Some(key) = bias {
            w.take(key, &[output])?
        } else {
            vec![0.; output]
        };
        Ok(Self {
            weights,
            bias,
            input,
        })
    }

    pub fn run(&self, k: &Kernels, x: &[f32], y: &mut [f32]) {
        let rows = x.len() / self.input;
        debug_assert_eq!(x.len(), rows * self.input);
        debug_assert_eq!(y.len(), rows * self.bias.len());
        if rows == 1 {
            (k.mv)(x, &self.weights, Some(&self.bias), y)
        } else {
            (k.mm)(x, rows, &self.weights, &self.bias, y)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn directory(tensors: serde_json::Value, bytes: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&json!({"version":1,"size":"small","splitter":"plain",
            "sha256":format!("{:x}",Sha256::digest(bytes)),"tensors":tensors}))
        .unwrap()
    }

    #[test]
    fn directory_rejects_invalid_payloads_and_ambiguous_names() {
        let bytes = 1f32.to_le_bytes();
        let entry = json!({"name":"a","shape":[1]});
        let d = directory(json!([entry]), &bytes);
        assert!(Weights::parse(&d, &2f32.to_le_bytes()).is_err());
        for (desc, payload) in [
            (json!([entry, entry]), bytes.repeat(2)),
            (json!([entry]), f32::NAN.to_le_bytes().to_vec()),
            (json!([entry]), vec![0; 3]),
            (json!([entry]), vec![0; 5]),
            (json!([{"name":"x","shape":[usize::MAX,2]}]), vec![]),
            (json!([{"name":"x","shape":[0]}]), vec![]),
        ] {
            assert!(Weights::parse(&directory(desc, &payload), &payload).is_err());
        }
        let (_, mut w) = Weights::parse(&d, &bytes).unwrap();
        assert!(w.take("a", &[]).is_err());
        let (_, w) = Weights::parse(&d, &bytes).unwrap();
        assert!(w.finish().is_err());
    }

    #[test]
    fn joint_models_require_their_exact_version_and_architecture() {
        let payload = 1f32.to_le_bytes();
        let hash = format!("{:x}", Sha256::digest(payload));
        let mut d = json!({"version":2,"architecture":"R48BZS","sha256":hash,
            "tensors":[{"name":"x","shape":[1]}]});
        for (model, width, shared) in [
            ("R48BZS", 40, true),
            ("R48BZ", 64, false),
            ("R48B", 64, false),
        ] {
            d["architecture"] = json!(model);
            let bytes = serde_json::to_vec(&d).unwrap();
            let (c, _) = Weights::parse(&bytes, &payload).unwrap();
            assert_eq!((c.width, c.shared, c.outputs()), (width, shared, 6));
            assert_eq!(c.lookahead(), model == "R48B");
            assert_eq!(bundle_info(&bytes, &hash, 4).unwrap(), (6, Some(model)));
            assert!(bundle_info(&bytes, &hash, 8).is_err());
        }
        for (field, value) in [
            ("version", json!(1)),
            ("version", json!(3)),
            ("architecture", json!("R48A")),
            ("lookahead_hops", json!(7)),
            ("splitter", json!("plain")),
            ("size", json!("medium")),
        ] {
            let mut bad = d.clone();
            bad[field] = value;
            assert!(Weights::parse(&serde_json::to_vec(&bad).unwrap(), &payload).is_err());
        }
    }

    #[test]
    fn linear_preserves_pytorch_row_order_and_bias() {
        let bytes: Vec<_> = [1f32, 2., 3., 4., 5., 6., -5., 7.]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let d = directory(
            json!([{"name":"l.weight","shape":[2,3]},{"name":"l.bias","shape":[2]}]),
            &bytes,
        );
        let (_, mut w) = Weights::parse(&d, &bytes).unwrap();
        let l = Linear::new(&mut w, "l", 3, 2, true).unwrap();
        w.finish().unwrap();
        let mut y = [0.; 4];
        l.run(
            &crate::native::kernels::SCALAR,
            &[1., 2., 3., -1., 0., 2.],
            &mut y,
        );
        assert_eq!(y, [9., 39., 0., 15.]);
    }
}
