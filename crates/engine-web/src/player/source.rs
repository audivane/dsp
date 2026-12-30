//! Decoded stereo source shared by playback and export. The player feed and
//! WAV jobs do separation on their own workers, never in the AudioWorklet.
use super::feed::to_stereo;
use crate::separation::{Mix, Separator};
use audivane_web_decode::Decoder;
use std::sync::{Arc, Mutex};

/// The feed samples this once per decode block. Render jobs own a private
/// snapshot. No lock is held during I/O, inference, or paced writes.
#[derive(Clone, Debug, Default)]
pub(super) struct Mixer(Arc<Mutex<Option<Mix>>>);

impl Mixer {
    fn snapshot(&self) -> Option<Mix> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set(&self, mix: Option<Mix>) -> Result<(), String> {
        if let Some(m) = mix {
            m.validate()?;
        }
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = mix;
        Ok(())
    }
}

pub(super) struct Source<'a> {
    decoder: &'a mut Decoder,
    block: usize,
    mixer: Mixer,
    isolated: Option<usize>,
    active: Option<(Mix, Box<Separator>)>,
    input: Vec<f32>,
    stereo: Vec<f32>,
    ready: Vec<f32>,
    cursor: usize,
    eof: bool,
}

impl<'a> Source<'a> {
    pub fn new(
        decoder: &'a mut Decoder,
        block: usize,
        mixer: Mixer,
        isolated: Option<usize>,
    ) -> Result<Self, String> {
        let channels = decoder.channels() as usize;
        if channels == 0 || block == 0 {
            return Err("Invalid decoder format".into());
        }
        if isolated.is_some_and(|i| i >= 6 || mixer.snapshot().is_none()) {
            return Err("Choose a Stems model and output.".into());
        }
        Ok(Self {
            decoder,
            block,
            mixer,
            isolated,
            active: None,
            input: vec![0.; channels * block.max(1024)],
            stereo: Vec::new(),
            ready: Vec::new(),
            cursor: 0,
            eof: false,
        })
    }

    /// Drain all samples already decoded before changing models. A restart
    /// at the audible position would repeat the entire queued output lead.
    fn flush(&mut self) -> Result<(), String> {
        if let Some((mix, mut stage)) = self.active.take() {
            stage.finish(mix.gains, self.isolated, &mut self.ready)?;
        }
        Ok(())
    }

    /// Zero frames means EOF. Reblock any priming delay or final partial hop
    /// so even the smallest DSP quantum never sees an oversized block.
    pub fn read(&mut self, out: &mut Vec<f32>, stop: &dyn Fn() -> bool) -> Result<usize, String> {
        out.clear();
        let channels = self.decoder.channels() as usize;
        while self.cursor == self.ready.len() && !self.eof {
            if stop() {
                return Err("Stems processing cancelled.".into());
            }
            self.ready.clear();
            self.cursor = 0;
            let mix = self.mixer.snapshot();
            if self
                .active
                .as_ref()
                .is_some_and(|(old, _)| Some(old.tier) != mix.map(|m| m.tier))
            {
                self.flush()?;
                continue;
            }
            let Some(mix) = mix else {
                let n = self
                    .decoder
                    .decode(&mut self.input[..self.block * channels])
                    .map_err(|e| e.to_string())?;
                to_stereo(&self.input[..n * channels], channels, out);
                return Ok(n);
            };
            if self.active.is_none() {
                self.active = Some((
                    mix,
                    Box::new(Separator::new(mix.tier, self.decoder.sample_rate())?),
                ));
            }
            let n = self
                .decoder
                .decode(&mut self.input[..1024 * channels])
                .map_err(|e| e.to_string())?;
            if n == 0 {
                self.eof = true;
                self.flush()?;
            } else if let Some((current, stage)) = self.active.as_mut() {
                *current = mix;
                to_stereo(&self.input[..n * channels], channels, &mut self.stereo);
                stage.push(&self.stereo, mix.gains, self.isolated, &mut self.ready)?;
            }
        }
        let end = (self.cursor + 2 * self.block).min(self.ready.len());
        out.extend_from_slice(&self.ready[self.cursor..end]);
        self.cursor = end;
        Ok(out.len() / 2)
    }
}
