//! Pool-level balancing for the machine tuner (spec 16, module 2): how much room a machine has.
//! Pure: no I/O, no clock.

use crate::fit::{KvShape, kv_per_token};
use crate::tune::{MemFacts, Mode};

/// What the pool knows about one installed model on a machine.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelFact {
    pub name: String,
    /// Size on disk, bytes.
    pub bytes: Option<u64>,
    pub shape: Option<KvShape>,
}

/// One machine as the pool sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineView {
    pub name: String,
    pub mode: Mode,
    /// Requests at once it takes now (the parallel limit).
    pub limit: usize,
    pub in_flight: u32,
    pub mem: MemFacts,
    /// Names of the models loaded now.
    pub loaded: Vec<String>,
    pub models: Vec<ModelFact>,
}

#[derive(Debug, Clone)]
pub struct BalanceCfg {
    /// Context a new request is assumed to need when sizing a cold load.
    pub ctx_tokens: u32,
    pub reserve_min: u64,
    pub reserve_frac: f64,
}

impl Default for BalanceCfg {
    fn default() -> Self {
        Self {
            ctx_tokens: 4096,
            reserve_min: 2 << 30,
            reserve_frac: 0.15,
        }
    }
}

/// How much more work a machine could take for `model` right now, 0.0 to 1.0:
/// free request slots, weighted by memory that is not needed by what is loaded.
pub fn spare(m: &MachineView, model: &str, cfg: &BalanceCfg) -> f64 {
    let limit = m.limit.max(1) as f64;
    let slot_spare = ((limit - f64::from(m.in_flight)).max(0.0) / limit).clamp(0.0, 1.0);
    slot_spare * (0.5 + 0.5 * mem_spare(m, model, cfg))
}

/// 1.0 when the model is loaded (it needs no new memory); else the share of the machine's memory
/// left after loading it and the reserve; 0.5 when the pool cannot tell.
fn mem_spare(m: &MachineView, model: &str, cfg: &BalanceCfg) -> f64 {
    if m.loaded.iter().any(|l| l == model) {
        return 1.0;
    }
    let weights = m
        .models
        .iter()
        .find(|f| f.name == model)
        .and_then(|f| f.bytes.map(|b| (b, f.shape)));
    let (Some(free), Some(total), Some((bytes, shape))) = (m.mem.free, m.mem.total, weights) else {
        return 0.5;
    };
    let kv = kv_per_token(shape).saturating_mul(u64::from(cfg.ctx_tokens));
    let reserve = cfg
        .reserve_min
        .max((total as f64 * cfg.reserve_frac) as u64);
    let left = free as f64 - bytes.saturating_add(kv) as f64 - reserve as f64;
    (left / total.max(1) as f64).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn view(limit: usize, in_flight: u32, free: Option<u64>, loaded: &[&str]) -> MachineView {
        MachineView {
            name: "m".into(),
            mode: Mode::Suggest,
            limit,
            in_flight,
            mem: MemFacts {
                total: Some(16 * GIB),
                free,
                unified: true,
                discrete_gpu: false,
            },
            loaded: loaded.iter().map(|s| s.to_string()).collect(),
            models: vec![ModelFact {
                name: "q".into(),
                bytes: Some(4 * GIB),
                shape: None,
            }],
        }
    }

    #[test]
    fn spare_range() {
        let cfg = BalanceCfg::default();
        for limit in [0, 1, 2, 8] {
            for in_flight in [0, 1, 2, 9] {
                for free in [None, Some(0), Some(GIB), Some(40 * GIB)] {
                    for loaded in [&[][..], &["q"][..]] {
                        let s = spare(&view(limit, in_flight, free, loaded), "q", &cfg);
                        assert!(
                            (0.0..=1.0).contains(&s),
                            "{limit} {in_flight} {free:?} {loaded:?}: {s}"
                        );
                    }
                }
            }
        }
        // idle with room is the top, full is zero
        assert!(spare(&view(2, 0, Some(15 * GIB), &["q"]), "q", &cfg) > 0.99);
        assert_eq!(spare(&view(2, 2, Some(15 * GIB), &["q"]), "q", &cfg), 0.0);
        // more free slots, more spare
        assert!(
            spare(&view(4, 1, None, &[]), "q", &cfg) > spare(&view(2, 1, None, &[]), "q", &cfg)
        );
    }

    #[test]
    fn spare_loaded_vs_cold() {
        let cfg = BalanceCfg::default();
        let cold = spare(&view(2, 0, Some(10 * GIB), &[]), "q", &cfg);
        let warm = spare(&view(2, 0, Some(10 * GIB), &["q"]), "q", &cfg);
        assert!(warm > cold, "warm {warm} cold {cold}");
        assert_eq!(warm, 1.0, "a loaded model needs no new memory");
        // a cold load that leaves less room has less spare; one that does not fit is the floor of 0.5 x slots
        let roomy = spare(&view(2, 0, Some(15 * GIB), &[]), "q", &cfg);
        let tight = spare(&view(2, 0, Some(7 * GIB), &[]), "q", &cfg);
        assert!(roomy > tight);
        assert_eq!(spare(&view(2, 0, Some(GIB), &[]), "q", &cfg), 0.5);
    }

    #[test]
    fn spare_unknown_memory() {
        let cfg = BalanceCfg::default();
        // free memory hidden: the memory part is 0.5, so spare = slots x 0.75
        assert!((spare(&view(2, 0, None, &[]), "q", &cfg) - 0.75).abs() < 1e-9);
        // model size unknown: the same
        let mut v = view(2, 0, Some(10 * GIB), &[]);
        v.models.clear();
        assert!((spare(&v, "q", &cfg) - 0.75).abs() < 1e-9);
    }
}
