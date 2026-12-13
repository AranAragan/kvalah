use super::*;

const MIB: u64 = 1 << 20;
const RESERVE: u64 = 1536 * MIB;
const ALLOCATOR: u64 = 768 * MIB;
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
pub(super) fn place(job: &Job, a: &Value, b: &Value) -> io::Result<Value> {
    let large = job.model() == "ministral";
    let whole = job.remote_role() == "train";
    let n = if large { 26 } else { 24 };
    let x = num(a, "free")?;
    let y = num(b, "free")?;
    let (full, all_kv) = cost(large, n, true);
    let mut alternatives = vec![];
    let mut chosen = None;
    let mut best = u64::MAX;
    for cut in 1..=n {
        if (!large && cut != if whole { 24 } else { 12 }) || (large && cut == n) {
            continue;
        }
        let other = if whole { n } else { n - cut };
        let (front, k1) = cost(large, cut, whole);
        let (rear, k2) = cost(large, other, true);
        let ok = job.task == "bulk" || (fits(x, front, k1) && fits(y, rear, k2));
        let score = cut
            .saturating_mul(num(a, "layer_us")?)
            .saturating_add(other.saturating_mul(num(b, "layer_us")?));
        let candidate = json!({"cut":cut,"feasible":ok,"weights":[front,rear],"kv_max":[k1,k2],"compute_us_estimate":score});
        if ok && score < best {
            chosen = Some(candidate.clone());
            best = score;
        }
        alternatives.push(candidate);
    }
    let mut plan = chosen.ok_or_else(|| reject("no safe split"))?;
    plan["alternatives"] = json!(alternatives);
    plan["nodes"] = json!([a, b]);
    plan["model"] = json!(if large { MINISTRAL } else { QWEN });
    plan["full_bytes"] = json!(full);
    plan["full_kv"] = json!(all_kv);
    plan["single_budget"] = json!([x.saturating_sub(RESERVE), y.saturating_sub(RESERVE)]);
    plan["allocator_bytes"] = json!(ALLOCATOR);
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
    #[test]
    fn inventory_budget() {
        assert_eq!(cost(true, 26, true).0, 6_858_012_672);
        assert_eq!(cost(false, 24, true).0, 988_065_536);
        assert!(!fits(8006 * MIB, cost(true, 26, true).0, 0));
        assert!(fits(5489 * MIB, cost(true, 9, false).0, 9 * 4096 * 256));
    }
}
