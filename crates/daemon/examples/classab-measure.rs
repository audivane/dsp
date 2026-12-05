//! Class AB work-cap measurement against scheduled deadlines or a spare
//! playback PCM (docs/classab-research.md). Builds only with the daemon
//! feature `classab-research`.

fn main() -> anyhow::Result<()> {
    audivane_dsp_daemon::engine::processor::class_ab_adaptive_measure::main()
}
