//! One rule for "will this model load on this machine" (spec 13, spec 14 module 1).
//! Used by the scheduler (`pool::rank_detail`) and, later, by the pod.

/// Cache shape of a model, from the backend's model info.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KvShape {
    pub layers: u32,
    pub kv_heads: u32,
    pub head_dim: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Yes,
    No { need: u64, free: u64 },
    Unknown,
}

/// Context memory per token when the model's shape is unknown: 0.125 MiB.
pub const KV_BYTES_PER_TOKEN: u64 = 131_072;

impl Fit {
    /// False only when the model is known not to fit; unknown memory never rules a machine out.
    pub fn may_fit(self) -> bool {
        !matches!(self, Fit::No { .. })
    }
}

/// Context memory per token: the model's own shape when known, else the constant.
pub fn kv_per_token(kv: Option<KvShape>) -> u64 {
    kv.map_or(KV_BYTES_PER_TOKEN, |k| {
        [k.layers, k.kv_heads, k.head_dim]
            .into_iter()
            .fold(4u64, |a, x| a.saturating_mul(u64::from(x)))
    })
}

pub fn fits(weights: u64, kv: Option<KvShape>, ctx_tokens: u32, free: Option<u64>) -> Fit {
    let Some(free) = free else {
        return Fit::Unknown;
    };
    let per_token = kv_per_token(kv);
    let need = weights.saturating_add(per_token.saturating_mul(u64::from(ctx_tokens.max(1))));
    // need <= 0.8 x free, in integers
    if u128::from(need) * 5 <= u128::from(free) * 4 {
        Fit::Yes
    } else {
        Fit::No { need, free }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_free_memory_is_unknown_whatever_else_is_given() {
        let shape = Some(KvShape {
            layers: 1,
            kv_heads: 1,
            head_dim: 1,
        });
        assert_eq!(fits(u64::MAX, shape, u32::MAX, None), Fit::Unknown);
        assert_eq!(fits(0, None, 0, None), Fit::Unknown);
    }

    #[test]
    fn without_a_shape_a_10_gb_model_at_4096_tokens_needs_13_171_088_640_bytes_free() {
        // KV = 4096 x 131_072 = 536_870_912; need = 10_536_870_912; free must be need / 0.8
        let w = 10_000_000_000;
        assert_eq!(fits(w, None, 4096, Some(13_171_088_640)), Fit::Yes);
        assert_eq!(
            fits(w, None, 4096, Some(13_171_088_639)),
            Fit::No {
                need: 10_536_870_912,
                free: 13_171_088_639
            }
        );
    }

    #[test]
    fn with_a_shape_the_cache_is_two_x_layers_x_heads_x_dim_x_ctx_x_two_bytes() {
        // 2 x 28 x 4 x 128 x 2 = 57_344 bytes a token; x 1000 = 57_344_000; need = 2_057_344_000
        let shape = Some(KvShape {
            layers: 28,
            kv_heads: 4,
            head_dim: 128,
        });
        let w = 2_000_000_000;
        assert_eq!(fits(w, shape, 1000, Some(2_571_680_000)), Fit::Yes);
        assert_eq!(
            fits(w, shape, 1000, Some(2_571_679_999)),
            Fit::No {
                need: 2_057_344_000,
                free: 2_571_679_999
            }
        );
    }

    #[test]
    fn zero_context_counts_as_one_token() {
        // need = 800 + 131_072 = 131_872; free must be 164_840
        assert_eq!(fits(800, None, 0, Some(164_840)), Fit::Yes);
        assert_eq!(
            fits(800, None, 0, Some(164_839)),
            Fit::No {
                need: 131_872,
                free: 164_839
            }
        );
    }

    #[test]
    fn maximal_inputs_do_not_overflow_and_do_not_fit() {
        let shape = Some(KvShape {
            layers: u32::MAX,
            kv_heads: u32::MAX,
            head_dim: u32::MAX,
        });
        assert_eq!(
            fits(u64::MAX, shape, u32::MAX, Some(u64::MAX)),
            Fit::No {
                need: u64::MAX,
                free: u64::MAX
            }
        );
        assert_eq!(
            fits(u64::MAX, None, u32::MAX, Some(u64::MAX)),
            Fit::No {
                need: u64::MAX,
                free: u64::MAX
            }
        );
    }

    #[test]
    fn only_a_no_rules_a_machine_out() {
        assert!(Fit::Yes.may_fit());
        assert!(Fit::Unknown.may_fit(), "never guess a machine out");
        assert!(!Fit::No { need: 2, free: 1 }.may_fit());
    }
}
