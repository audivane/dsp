use super::Rt;
use crate::endpoint::{EP_DSP, EndpointBackend, EpState, Exchange, ep_of};
use crate::system::{Dac, DacSystem};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_io_core::varispeed::r#loop::{PeriodPlan, PeriodRun};
use audivane_io_core::varispeed::sched::PullKind;
use std::sync::atomic::Ordering;

impl<S: DacSystem, P: EngineAudioProcessor> Rt<S, P> {
    /// Plan, exchange, process and write one period. `qpc_ns` 0: the
    /// first period, before the device starts.
    pub(super) fn period(
        &mut self,
        st: &[EpState; 2],
        qpc_ns: u64,
        first: bool,
        io_deadline: Option<std::time::Instant>,
    ) -> Result<(), S::Error> {
        let p = self.params.expect("open device has params");
        let ch = self.channels;
        let period = p.period_frames as usize;
        let active = ep_of(self.sink);
        let other = 1 - active;
        self.reset_transport(active);
        let feeding = self.feeding();
        let reopening = self.drain.is_some_and(|d| d.reopen);
        let stage = self.vs_handover(first);
        if active != EP_DSP {
            // Direct took over: the DSP stream's carried frames go unused.
            self.drop_carry();
        }
        if stage.is_none() {
            // A stage that starts again starts without earlier frames.
            self.feed.forget();
        }

        let need = period.saturating_sub(self.staged);
        let n_in = self.ratio.frames_in_for(self.pos, need);
        let n_out = self.ratio.frames_out(self.pos, n_in);
        let mut x = Exchange {
            seq: [st[0].format.seq, st[1].format.seq],
            keep: [false; 2],
            qpc_ns: if first { S::now_ns() } else { qpc_ns },
            io_deadline,
            ..Exchange::default()
        };
        if reopening {
            // Only the outgoing stream's frames (a new one waits).
            x.seq[active] = self.play_seq;
        } else {
            self.play_seq = st[active].format.seq;
        }
        self.fade_in.keep_for((active, self.play_seq));
        // Under a reopen's fade, only the input the fade plays.
        let real = match self.drain {
            Some(d) if d.feed => n_in.min(d.feed_left),
            _ => n_in,
        };
        let fill = self.feed.fill();
        // The carry, or the stage's look-ahead, holds an earlier stream's
        // frames (a same-rate stream followed it with no fade between):
        // the stage plays them out to their end and fades out (an `End`
        // pull's padding), and takes the new stream's frames, ramping in,
        // once it did.
        let stale = stage.is_some()
            && !reopening
            && self.feed.last_seq().is_some_and(|q| q != x.seq[active]);
        // The raw path takes what a stopped stage left in the carry first
        // (at a stream's end too); a reopen's tail after its input, none.
        let carried = if stage.is_some() {
            0
        } else if feeding {
            real.min(fill)
        } else if !reopening {
            n_in.min(fill)
        } else {
            0
        };
        if feeding {
            x.want[active] = match stage {
                Some(_) if stale => 0,
                // What this period's pulls can take: a reopen's last fade
                // period asks only for what it plays.
                Some(v) => self.feed.want(v.max_frames, real, v.peak),
                None => real - carried,
            };
            x.keep[active] = true;
        }
        x.want[other] = if reopening {
            0
        } else {
            self.idle_share(other, &st[other], &p)
        };
        // Consumed before this exchange and not heard yet: the DAC's queue
        // and the chain's delay (nominal frames, each taking `s` source
        // frames through a stage), and the carry. The backend adds what
        // the exchange keeps.
        let delay = self.shared.delay_frames.load(Ordering::Relaxed).max(0)
            + self.processor.latency_out_frames(self.sink) as i64
            + self.staged as i64;
        let delay_in = delay * i64::from(self.graph_rate) / i64::from(p.rate.max(1));
        let speed = stage.map_or(1.0, |v| v.speed);
        x.in_flight[active] = (delay_in as f64 * speed).round() as i64 + fill as i64;
        let got = self.exchange(&x);
        let gap = self.reset_transport(active);
        self.note_consumed(&x, got);
        let s = &self.shared;
        if active == EP_DSP {
            s.direct_drained_unused
                .fetch_add(got[other] as u64, Ordering::Relaxed);
        } else {
            s.dsp_drained_unused
                .fetch_add(got[other] as u64, Ordering::Relaxed);
        }

        if !self.measurement_only(active, &st[active])
            && (gap
                || (feeding && !reopening && got[active] == 0 && self.eps.input_pending(active)))
        {
            // Clock the DAC without reporting a driver transition as
            // varispeed underfeed or advancing audio held by the stage.
            self.dac.as_mut().expect("open device").write_silence()?;
            // Silence between the processor's blocks: a gap followers
            // cannot follow.
            self.processor.output_gap(period);
            self.trailing_silence = self.trailing_silence.saturating_add(period);
            s.frames_out.fetch_add(period as u64, Ordering::Relaxed);
            return Ok(());
        }

        if let Some(dac) = &self.dac {
            let (device, pair) = dac.output_route();
            self.processor.note_output_route(device, pair);
        }
        let (taken, short) = if stage.is_some() {
            // Once the client stopped (its last frames left), or for an
            // earlier stream's frames, a short pull is the stream's end.
            let ending = !st[active].running || stale || self.eps.ending(active);
            self.stage_period(
                x.seq[active],
                got[active],
                n_in,
                real,
                feeding,
                reopening,
                ending,
            )
        } else {
            self.raw_period(n_in, real, carried, feeding)
        };
        if let Some(d) = self.drain.as_mut()
            && d.feed
        {
            d.feed_left -= real;
        }
        let s = &self.shared;
        if active == EP_DSP {
            s.dsp_popped.fetch_add(taken as u64, Ordering::Relaxed);
        } else {
            s.direct_popped.fetch_add(taken as u64, Ordering::Relaxed);
        }
        if self.drain.is_none()
            && short > 0
            && st[active].running
            && !first
            && self.eps.underfed(active)
        {
            s.ring_underruns.fetch_add(1, Ordering::Relaxed);
            let (periods, frames) = if active == EP_DSP {
                (&s.dsp_zero_periods, &s.dsp_zero_frames)
            } else {
                (&s.direct_zero_periods, &s.direct_zero_frames)
            };
            periods.fetch_add(1, Ordering::Relaxed);
            frames.fetch_add(short as u64, Ordering::Relaxed);
        }
        self.pos += n_in as u64;
        self.staged += n_out;

        self.trailing_silence = if let Some(d) = self.drain {
            period.saturating_sub(d.tail_left)
        } else if self.eps.ending(active) && stage.is_none() {
            let last = self.staged.saturating_sub(n_out)
                + self.ratio.frames_out(self.pos - n_in as u64, taken);
            period.saturating_sub(last)
        } else {
            0
        };
        let period_samples = period * ch;
        let block = &mut self.stage[..period_samples];
        if let Some(d) = self.drain.as_mut() {
            d.apply(block, ch);
        }
        self.fade_in.apply(block, ch);
        let tap = &mut self.tap;
        let dac = self.dac.as_mut().expect("open device");
        dac.write(block, &mut |bytes| {
            if let Some(t) = tap.as_mut() {
                t.push(bytes);
            }
        })?;
        self.stage.copy_within(period_samples..self.staged * ch, 0);
        self.staged -= period;
        self.shared
            .frames_out
            .fetch_add(period as u64, Ordering::Relaxed);
        Ok(())
    }

    /// The period's `n_in` nominal frames without a stage: the carry's
    /// `carried` frames, then the endpoint's (`real` in all), then zeros.
    /// Returns the frames taken and the frames short of `n_in`.
    fn raw_period(
        &mut self,
        n_in: usize,
        real: usize,
        carried: usize,
        feeding: bool,
    ) -> (usize, usize) {
        let ch = self.channels;
        let active = ep_of(self.sink);
        let (buf, other_buf) = if active == EP_DSP {
            (&mut self.in_dsp, &mut self.in_direct)
        } else {
            self.direct_dirty = true;
            (&mut self.in_direct, &mut self.in_dsp)
        };
        let n = n_in * ch;
        let mut taken = self.feed.pop(&mut buf[..carried * ch]);
        if feeding {
            taken += self.eps.take(active, &mut buf[taken * ch..real * ch]);
        }
        buf[taken * ch..n].fill(0.0);
        other_buf[..n].fill(0.0);
        let out = &mut self.stage
            [self.staged * ch..(self.staged + self.ratio.frames_out(self.pos, n_in)) * ch];
        self.processor.process_block(
            self.sink,
            &self.in_dsp[..n],
            &self.in_direct[..n],
            out,
            ch,
            self.ratio,
            self.graph_rate,
            self.pos,
        );
        (taken, n_in - taken)
    }

    /// The period's `n_in` nominal frames through the stage. The `got`
    /// frames the exchange kept go into the carry first. While feeding,
    /// the first `real` frames pull from the carry (a shortfall is
    /// underfeed, or with `ending` the stream's end); the rest pull as
    /// padding: at a stream's end from the carry (a shortfall is its end),
    /// under a reopen's fade after its input from nothing, so the carry
    /// waits for the stream to resume. At a stream's end the stage fades
    /// its source out before the padding. Returns the frames taken from
    /// the carry and the frames short of the played pulls.
    #[allow(clippy::too_many_arguments)]
    fn stage_period(
        &mut self,
        seq: u64,
        got: usize,
        n_in: usize,
        real: usize,
        feeding: bool,
        reopening: bool,
        ending: bool,
    ) -> (usize, usize) {
        let ch = self.channels;
        if feeding {
            self.feed.absorb(&mut self.eps, EP_DSP, got, seq);
        }
        if std::mem::take(&mut self.direct_dirty) {
            self.in_direct.fill(0.0);
        }
        let (play, rest) = if feeding {
            (real, n_in - real)
        } else {
            (0, n_in)
        };
        let now = S::now_ns();
        let mut taken = 0;
        let mut short = 0;
        let mut pos = self.pos;
        let mut off = self.staged;
        let play_kind = if ending {
            PullKind::End
        } else {
            PullKind::Play
        };
        let (rest_kind, rest_from_carry) = if reopening {
            (PullKind::Drain, false)
        } else {
            (PullKind::End, true)
        };
        // The stage faded out at a stream's end (a short `End` pull).
        let mut faded = false;
        for (part, kind, from_carry) in
            [(play, play_kind, true), (rest, rest_kind, rest_from_carry)]
        {
            if part == 0 {
                continue;
            }
            let out_n = self.ratio.frames_out(pos, part);
            let plan = PeriodPlan {
                sink: self.sink,
                ratio: self.ratio,
                graph_rate: self.graph_rate,
                channels: ch,
                pos,
                n_in: part,
                n_out: out_n,
                kind,
                source_limit: None,
                prime_wait_ns: None,
                poll: false,
                quantum: u64::from(self.feed.vs.timing().quantum),
            };
            let out = &mut self.stage[off * ch..(off + out_n) * ch];
            let run = self.feed.run(
                &mut self.processor,
                now,
                from_carry,
                &mut self.in_dsp,
                &self.in_direct,
                out,
                &self.shared.varispeed_cmd,
                plan,
            );
            match run {
                Some(PeriodRun {
                    taken: t,
                    pulled,
                    underfeed,
                    ..
                }) => {
                    taken += t;
                    if underfeed {
                        short += pulled - t;
                    }
                    faded |= kind == PullKind::End && pulled > t;
                }
                None => {
                    // Not reached (the stage ran at the period's start):
                    // the part plays silence.
                    let n = part * ch;
                    self.in_dsp[..n].fill(0.0);
                    self.processor.process_block(
                        self.sink,
                        &self.in_dsp[..n],
                        &self.in_direct[..n],
                        out,
                        ch,
                        self.ratio,
                        self.graph_rate,
                        pos,
                    );
                }
            }
            pos += part as u64;
            off += out_n;
        }
        if faded {
            // The stream's last frames faded out: the next stream starts
            // without a boundary (and ramps in after the fade).
            self.feed.forget();
        }
        (taken, short)
    }

    /// A silent period while the device plays out the flushed tail (the
    /// idle endpoint is still consumed).
    pub(super) fn silent_period(
        &mut self,
        st: &[EpState; 2],
        qpc_ns: u64,
        io_deadline: std::time::Instant,
    ) -> Result<(), S::Error> {
        let p = self.params.expect("open device has params");
        let mut x = Exchange {
            seq: [st[0].format.seq, st[1].format.seq],
            qpc_ns,
            io_deadline: Some(io_deadline),
            ..Exchange::default()
        };
        // Before a reopen the streams wait instead.
        if !self.drain.is_some_and(|d| d.reopen) {
            for ep in 0..2 {
                x.want[ep] = self.idle_share(ep, &st[ep], &p);
            }
        }
        let active = ep_of(self.sink);
        if self.play_seq == x.seq[active] {
            x.want[active] = 0;
            let lead = self.shared.delay_frames.load(Ordering::Relaxed).max(0) as usize;
            let audible_lead = lead.saturating_sub(self.trailing_silence);
            x.in_flight[active] =
                audible_lead as i64 * i64::from(self.graph_rate) / i64::from(p.rate.max(1));
        }
        let got = self.exchange(&x);
        self.reset_transport(active);
        self.note_consumed(&x, got);
        if let Some(d) = self.drain.as_mut() {
            // An EOS still in Run needs one update with zero source lag.
            if !self.eps.ending(active)
                || (x.in_flight[active] == 0 && !self.eps.input_pending(active))
            {
                d.silent_left = d.silent_left.saturating_sub(1);
            }
        }
        self.shared
            .drain_silence_periods
            .fetch_add(1, Ordering::Relaxed);
        self.dac.as_mut().expect("open device").write_silence()?;
        // After the tail: the master's position ends with it.
        self.processor.output_gap(p.period_frames as usize);
        self.trailing_silence = self
            .trailing_silence
            .saturating_add(p.period_frames as usize);
        Ok(())
    }
}
