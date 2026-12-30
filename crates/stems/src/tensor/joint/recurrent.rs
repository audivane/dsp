use super::{Kernels, Linear, TOKENS, Weights};

struct Gru {
    input: Linear,
    hidden: Linear,
    state: Vec<f32>,
    gi: Vec<f32>,
    gh: Vec<f32>,
}

impl Gru {
    fn new(w: &mut Weights, name: &str, width: usize, size: usize) -> Result<Self, String> {
        let mut layer = |kind: &str, input: usize| {
            Linear::from_names(
                w,
                &format!("memory.{name}.weight_{kind}_l0"),
                &format!("memory.{name}.bias_{kind}_l0"),
                input,
                3 * size,
            )
        };
        Ok(Self {
            input: layer("ih", width)?,
            hidden: layer("hh", size)?,
            state: vec![0.; TOKENS * size],
            gi: vec![0.; TOKENS * 3 * size],
            gh: vec![0.; TOKENS * 3 * size],
        })
    }

    fn advance(&mut self, k: &Kernels, slots: &[f32]) {
        self.input.run(k, slots, &mut self.gi);
        self.hidden.run(k, &self.state, &mut self.gh);
        let size = self.state.len() / TOKENS;
        for ((h, i), r) in self
            .state
            .chunks_exact_mut(size)
            .zip(self.gi.chunks_exact(3 * size))
            .zip(self.gh.chunks_exact(3 * size))
        {
            (k.gates)(i, r, h);
        }
    }
}

pub(super) struct Recurrent {
    fast: Gru,
    slow: Gru,
    read: Linear,
    combined: Vec<f32>,
}

impl Recurrent {
    pub(super) fn new(
        w: &mut Weights,
        width: usize,
        fast: usize,
        slow: usize,
    ) -> Result<Self, String> {
        Ok(Self {
            fast: Gru::new(w, "fast", width, fast)?,
            slow: Gru::new(w, "slow", width, slow)?,
            read: Linear::new(w, "memory.slot_read", fast + slow, width, false)?,
            combined: vec![0.; TOKENS * (fast + slow)],
        })
    }

    pub(super) fn reset(&mut self) {
        self.fast.state.fill(0.);
        self.slow.state.fill(0.);
    }

    pub(super) fn run(&mut self, k: &Kernels, slots: &[f32], past: &mut [f32]) {
        // Read both old states. The writes see only the projected carrier,
        // before the strict-past read is added to the slots.
        let f = self.fast.state.len() / TOKENS;
        let s = self.slow.state.len() / TOKENS;
        for ((out, fast), slow) in self
            .combined
            .chunks_exact_mut(f + s)
            .zip(self.fast.state.chunks_exact(f))
            .zip(self.slow.state.chunks_exact(s))
        {
            out[..f].copy_from_slice(fast);
            out[f..].copy_from_slice(slow);
        }
        self.read.run(k, &self.combined, past);
        self.fast.advance(k, slots);
        self.slow.advance(k, slots);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::kernels::SCALAR;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn read_precedes_write_and_reset_clears_both_branches() {
        // Scalar GRUs with update=0.5 and opposite input signs.
        let mut tensors = Vec::new();
        let mut bytes = Vec::new();
        for (name, sign) in [("fast", 1f32), ("slow", -1.)] {
            for (kind, candidate) in [("ih", sign), ("hh", 0.)] {
                tensors
                    .push(json!({"name":format!("memory.{name}.weight_{kind}_l0"),"shape":[3,1]}));
                tensors.push(json!({"name":format!("memory.{name}.bias_{kind}_l0"),"shape":[3]}));
                bytes.extend(
                    [0., 0., candidate, 0., 0., 0.]
                        .into_iter()
                        .flat_map(f32::to_le_bytes),
                );
            }
        }
        tensors.push(json!({"name":"memory.slot_read.weight","shape":[1,2]}));
        bytes.extend([3., 1.].into_iter().flat_map(f32::to_le_bytes));
        let directory = json!({"version":2,"architecture":"R48BZS","tensors":tensors,
            "sha256":format!("{:x}",Sha256::digest(&bytes))});
        let (_, mut w) = Weights::parse(directory.to_string().as_bytes(), &bytes).unwrap();
        let mut memory = Recurrent::new(&mut w, 1, 1, 1).unwrap();
        let mut slots = [0.; TOKENS];
        let mut past = [0.; TOKENS];
        slots[17] = 1.;
        memory.run(&SCALAR, &slots, &mut past);
        assert_eq!(past, [0.; TOKENS]);
        for factor in [1., 0.5] {
            slots.fill(0.);
            memory.run(&SCALAR, &slots, &mut past);
            assert!((past[17] - factor * 1f32.tanh()).abs() < 1e-5);
            past[17] = 0.;
            assert_eq!(past, [0.; TOKENS]);
        }
        memory.reset();
        memory.run(&SCALAR, &slots, &mut past);
        assert_eq!(past, [0.; TOKENS]);
    }
}
