use super::*;

const MIB: u64 = 1 << 20;
const RESERVE: u64 = 1536 * MIB;
const ALLOCATOR: u64 = 768 * MIB;
fn pins(large: bool) -> Value {
    if large {
        json!({
            "config.json":"c89d1a0b4f237d2892ce911d1fe03e9e5a4834579f7149ebc715a4c3fa564214",
            "model-00001-of-00002.safetensors":"b3821ebc30884f66e3d26d339e161641f34b91ed916627011e7b08e5f1edd884",
            "model-00002-of-00002.safetensors":"718d087fa591fd4356b7241f293c24219399d86f092d46cf36f765051498033a",
            "model.safetensors.index.json":MINISTRAL,
            "tokenizer.json":"d5f6046775b112f0e2d456ee9dba450684ab964fe5c4e231599bdc6773028135"
        })
    } else {
        json!({
            "config.json":"18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
            "model.safetensors":QWEN,
            "tokenizer.json":"c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539"
        })
    }
}

fn cost(large: bool, count: u64, last: bool) -> (u64, u64) {
    let (embed, block, norm, kv) = if large {
        (805306368, 232796160, 6144, 4096)
    } else {
        (272269312, 29824768, 1792, 512)
    };
    (
        embed + block * count + if last { norm } else { 0 },
        kv * count * 256,
    )
}
fn fits(free: u64, weights: u64, kv: u64) -> bool {
    free >= RESERVE + ALLOCATOR + weights + kv
}
/// Admission cost for the suffix-only MLX process, excluding the independent
/// host reserve. Matches the bounded loader and the maximum live KV capacity.
pub fn mlx_suffix_bytes(model: &str, cut: u64) -> io::Result<u64> {
    let (large, layers) = match model {
        "qwen" if cut == 12 => (false, 24),
        "ministral" if (1..26).contains(&cut) => (true, 26),
        _ => return Err(reject("unsupported MLX decoder split")),
    };
    let (weights, kv) = cost(large, layers - cut, true);
    Ok(weights + kv + ALLOCATOR)
}

pub(super) fn place(job: &Job, a: &Value, b: &Value) -> io::Result<Value> {
    let large = job.model() == "ministral";
    let whole = job.remote_role() == "train";
    let n = if large { 26 } else { 24 };
    let x = num(a, "free")?;
    let y = num(b, "free")?;
    let (full, all_kv) = cost(large, n, true);
    let decode = job.remote_role() == "suffix";
    let mlx = b["backend"] == "MLX fp16";
    let (suffix_budget, suffix_reserve) = if mlx {
        let cap = num(b, "mlx_limit")?;
        let reserve = num(b, "reserve")?;
        ensure(
            decode
                && b["pressure"] == "normal"
                && b["ram"] == y
                && reserve >= 768 * MIB
                && cap >= 3072 * MIB
                && cap <= y.saturating_sub(reserve)
                && cap <= num(b, "total")?.saturating_mul(3) / 5,
            "unqualified MLX suffix",
        )?;
        (cap, reserve)
    } else {
        (y.saturating_sub(RESERVE), RESERVE)
    };
    if decode {
        ensure(
            a["backend"] == "CUDA fp16" && (mlx || b["backend"] == "CUDA fp16"),
            "unsupported decoder pair",
        )?;
        for node in [a, b] {
            ensure(
                num(node, "free")? <= num(node, "total")?
                    && (1..=1_000_000).contains(&num(node, "layer_us")?),
                "unqualified decoder capability",
            )?;
        }
    }
    let mut alternatives = vec![];
    let mut chosen = None;
    let mut best = (u64::MAX, u64::MAX);
    for cut in 1..=n {
        if (!large && cut != if whole { 24 } else { 12 }) || (large && cut == n) {
            continue;
        }
        let other = if whole { n } else { n - cut };
        let (front, k1) = cost(large, cut, whole);
        let (rear, k2) = cost(large, other, true);
        let suffix_required = if mlx {
            mlx_suffix_bytes(job.model(), cut)?
        } else {
            ALLOCATOR + rear + k2
        };
        // The Windows admission check includes the final norm on both ranks.
        let margin = if large { 6144 } else { 0 };
        let ok =
            job.task == "bulk" || (fits(x, front + margin, k1) && suffix_budget >= suffix_required);
        let score = cut
            .saturating_mul(num(a, "layer_us")?)
            .saturating_add(other.saturating_mul(num(b, "layer_us")?));
        let need = [
            RESERVE + ALLOCATOR + front + margin + k1,
            suffix_reserve.saturating_add(suffix_required),
        ];
        let headroom = [
            x.saturating_sub(need[0]),
            suffix_budget.saturating_sub(suffix_required),
        ];
        let candidate = json!({"cut":cut,"feasible":ok,"weights":[front,rear],"kv_max":[k1,k2],
            "required_free":need,"headroom":headroom,"compute_us_estimate":score});
        // A single sequence traverses both segments serially. Equal latency
        // estimates prefer the split with the largest worst-device headroom.
        let rank = (score, u64::MAX - headroom[0].min(headroom[1]));
        if ok && rank < best {
            chosen = Some(candidate.clone());
            best = rank;
        }
        alternatives.push(candidate);
    }
    let mut plan = chosen.ok_or_else(|| reject("no safe split"))?;
    plan["alternatives"] = json!(alternatives);
    plan["nodes"] = json!([a, b]);
    plan["model"] = json!(if large { MINISTRAL } else { QWEN });
    plan["full_bytes"] = json!(full);
    plan["full_kv"] = json!(all_kv);
    plan["single_budget"] = json!([x.saturating_sub(RESERVE), suffix_budget]);
    plan["allocator_bytes"] = json!(ALLOCATOR);
    if decode {
        let cut = num(&plan, "cut")?;
        plan["pins"] = pins(large);
        plan["source"] = if large {
            json!({"model":"mistralai/Ministral-3-3B-Instruct-2512-BF16",
                "revision":"ef287ce8b4b5f858eaf679e9d6402265beb8624f","scope":"text"})
        } else {
            json!({"model":"Qwen/Qwen2.5-0.5B-Instruct","scope":"text"})
        };
        plan["weights_only_exceed_each_gpu_budget"] =
            json!(full > x.saturating_sub(RESERVE) && full > suffix_budget);
        plan["memory_domains"] = json!([
            "dedicated-vram",
            if mlx {
                "unified-metal"
            } else {
                "dedicated-vram"
            }
        ]);
        plan["node_reserves"] = json!([RESERVE, suffix_reserve]);
        plan["rotary"] = json!(if mlx { "signed-prefix-fp16" } else { "local" });
        plan["reserve_bytes"] = json!(RESERVE);
        plan["ownership"] = json!([
            {"layers":[0,cut],"embedding":true,"output":false,"kv":"local"},
            {"layers":[cut,n],"embedding":false,"output":true,"kv":"local"}
        ]);
        plan["tied_matrix_replica_bytes"] = json!(cost(large, 0, false).0);
        plan["kv_capacity_positions"] = json!(256);
        plan["precision"] =
            json!({"files":"bf16","weights":"fp16","boundary":"fp16","logits":"fp32"});
        plan["sampling"] = pipeline::sampling(job);
        plan["placement_objective"] =
            json!("minimize serial layer estimate, then maximize minimum headroom");
        plan["layer_us_source"] = json!("enrollment");
    }
    plan["generation"] = json!(job.generation);
    plan["scope"] = json!(job.task);
    Ok(plan)
}
pub(super) fn verify_inventory(v: &Value, large: bool, begin: u64, end: u64) -> io::Result<()> {
    let (model, tokenizer, n) = if large {
        (
            MINISTRAL,
            "d5f6046775b112f0e2d456ee9dba450684ab964fe5c4e231599bdc6773028135",
            26,
        )
    } else {
        (
            QWEN,
            "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
            24,
        )
    };
    ensure(
        v["first"] == begin
            && v["last_exclusive"] == end
            && begin < end
            && end <= n
            && v["model"] == model
            && v["tokenizer"] == tokenizer
            && v["weights"] == cost(large, end - begin, end == n).0,
        "wrong model, tokenizer or ownership",
    )?;
    let mut actual = v["inventory"]
        .as_array()
        .ok_or_else(|| reject("inventory missing"))?
        .clone();
    actual.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
    let expected = if large {
        let mut expected = vec![json!([
            "language_model.model.embed_tokens.weight",
            [131072, 3072],
            805306368
        ])];
        for i in begin..end {
            for (name, out, input) in [
                ("mlp.down_proj", 3072_u64, 9216_u64),
                ("mlp.gate_proj", 9216, 3072),
                ("mlp.up_proj", 9216, 3072),
                ("self_attn.q_proj", 4096, 3072),
                ("self_attn.k_proj", 1024, 3072),
                ("self_attn.v_proj", 1024, 3072),
                ("self_attn.o_proj", 3072, 4096),
            ] {
                expected.push(json!([
                    format!("language_model.model.layers.{i}.{name}.weight"),
                    [out, input],
                    out * input * 2
                ]));
            }
            for name in ["input_layernorm", "post_attention_layernorm"] {
                expected.push(json!([
                    format!("language_model.model.layers.{i}.{name}.weight"),
                    [3072],
                    6144
                ]));
            }
        }
        if end == n {
            expected.push(json!(["language_model.model.norm.weight", [3072], 6144]));
        }
        expected.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
        digest(&json!(expected))?
    } else {
        match (begin, end) {
            (0, 12) => "4820c8e617fc4f5d13947015f05b162a14f542b639bd9c51e532a288c630ede9",
            (12, 24) => "8f591ae103a3de8974e1557d82888456d83d4dfab516489415277476d23f65f0",
            (0, 24) => "8517928ea0d4ebf0ce8fc4dd81b732b8829806750049eb6f01a6cfc6c9bca927",
            _ => return Err(reject("unknown qwen split")),
        }
        .into()
    };
    ensure(
        digest(&json!(actual))? == expected,
        "resident tensor mismatch",
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    fn plan(x: u64, y: u64, a: u64, b: u64) -> io::Result<Value> {
        let cap = |free: u64, layer_us: u64| {
            json!({"free":free,"total":8192*MIB,
            "backend":"CUDA fp16","layer_us":layer_us})
        };
        place(
            &Job {
                task: "diagnostic-3b".into(),
                seed: 39017,
                generation: 1,
                experiment: "plan".into(),
                prompt: "Paris".into(),
                limit: 2,
            },
            &cap(x, a),
            &cap(y, b),
        )
    }
    #[test]
    fn balances_compute_without_shrinking_the_single_device_threshold() {
        let p = plan(5664 * MIB, 8006 * MIB, 200, 600).unwrap();
        assert_eq!(p["cut"], 11);
        assert_eq!(p["alternatives"].as_array().unwrap().len(), 25);
        assert_eq!(p["weights_only_exceed_each_gpu_budget"], true);
        let full = cost(true, 26, true).0;
        assert_eq!(
            plan(5664 * MIB, full + RESERVE, 200, 600).unwrap()["weights_only_exceed_each_gpu_budget"],
            false
        );
        assert!(plan(4000 * MIB, 4000 * MIB, 200, 600).is_err());
        assert!(plan(5664 * MIB, 8006 * MIB, 0, 600).is_err());
        let slow_front = plan(5664 * MIB, 8006 * MIB, 600, 200).unwrap();
        assert!(slow_front["cut"].as_u64().unwrap() < 11);
    }
    #[test]
    fn mlx_uses_available_unified_memory_and_policy_limit() {
        let mut job = Job {
            task: "diagnostic".into(),
            seed: 39017,
            generation: 1,
            experiment: "plan".into(),
            prompt: "Paris".into(),
            limit: 2,
        };
        let a = json!({"backend":"CUDA fp16","total":8192*MIB,"free":5664*MIB,"layer_us":1508});
        let mut b = json!({"backend":"MLX fp16","total":16384*MIB,"ram":10240*MIB,
            "free":10240*MIB,"reserve":2048*MIB,"pressure":"normal","mlx_limit":4096*MIB,"layer_us":5000});
        let small = place(&job, &a, &b).unwrap();
        assert_eq!(small["single_budget"][1], 4096 * MIB);
        assert_eq!(small["cut"], 12);
        job.task = "diagnostic-3b".into();
        assert!(place(&job, &a, &b).is_err());
        b["mlx_limit"] = json!(mlx_suffix_bytes("ministral", 11).unwrap());
        assert_eq!(place(&job, &a, &b).unwrap()["cut"], 11);
        b["pressure"] = json!("warning");
        assert!(place(&job, &a, &b).is_err());
        assert!(mlx_suffix_bytes("qwen", 11).is_err());
        assert!(mlx_suffix_bytes("ministral", 26).is_err());
    }
    #[test]
    fn inventory_budget() {
        assert_eq!(cost(true, 26, true).0, 6_858_012_672);
        assert_eq!(cost(false, 24, true).0, 988_065_536);
        assert!(!fits(8006 * MIB, cost(true, 26, true).0, 0));
        assert!(fits(5489 * MIB, cost(true, 9, false).0, 9 * 4096 * 256));
    }
}
