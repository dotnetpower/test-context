//! Pure graph and string matching algorithms shared across `ast_graph` query and build passes.

/// Computes iterative Tarjan Strongly Connected Components (in reverse topological order)
/// and propagates reachability bitsets bottom-up across the condensed DAG.
const MAX_SCC_BITSET_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn compute_scc_reachability_bitsets(
    adj: &[Vec<u32>],
) -> Option<(Vec<u32>, Vec<Vec<u64>>)> {
    let n = adj.len();
    let mut index = vec![u32::MAX; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<u32> = Vec::with_capacity(n.min(1024));
    let mut node_to_scc = vec![u32::MAX; n];
    let mut scc_members: Vec<Vec<u32>> = Vec::new();
    let mut next_index = 0u32;
    let mut dfs_stack: Vec<(u32, usize)> = Vec::with_capacity(n.min(1024));

    for start in 0..n {
        if index[start] != u32::MAX {
            continue;
        }
        let s = start as u32;
        index[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(s);
        on_stack[start] = true;
        dfs_stack.push((s, 0));

        while let Some((v, edge_idx)) = dfs_stack.last_mut() {
            let v_u = *v as usize;
            if *edge_idx < adj[v_u].len() {
                let w = adj[v_u][*edge_idx];
                *edge_idx += 1;
                let w_u = w as usize;
                if index[w_u] == u32::MAX {
                    index[w_u] = next_index;
                    lowlink[w_u] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w);
                    on_stack[w_u] = true;
                    dfs_stack.push((w, 0));
                } else if on_stack[w_u] && index[w_u] < lowlink[v_u] {
                    lowlink[v_u] = index[w_u];
                }
            } else {
                let finished = *v;
                let finished_u = finished as usize;
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    let p_u = parent as usize;
                    if lowlink[finished_u] < lowlink[p_u] {
                        lowlink[p_u] = lowlink[finished_u];
                    }
                }
                if lowlink[finished_u] == index[finished_u] {
                    let scc_id = scc_members.len() as u32;
                    let mut members = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        let w_u = w as usize;
                        on_stack[w_u] = false;
                        node_to_scc[w_u] = scc_id;
                        members.push(w);
                        if w == finished {
                            break;
                        }
                    }
                    scc_members.push(members);
                }
            }
        }
    }

    // Tarjan emits SCCs in reverse topological order: every outgoing edge goes to a lower SCC ID.
    let words = n.div_ceil(64);
    let estimated_bytes = scc_members
        .len()
        .saturating_mul(words)
        .saturating_mul(std::mem::size_of::<u64>());
    if estimated_bytes > MAX_SCC_BITSET_BYTES {
        return None;
    }
    let mut scc_bits: Vec<Vec<u64>> = Vec::with_capacity(scc_members.len());
    for (scc_id, members) in scc_members.iter().enumerate() {
        let mut bits = vec![0u64; words];
        for &u in members {
            bits[(u as usize) / 64] |= 1u64 << ((u as usize) % 64);
        }
        for &u in members {
            for &w in &adj[u as usize] {
                let child_scc = node_to_scc[w as usize] as usize;
                if child_scc < scc_id {
                    let child_bits = &scc_bits[child_scc];
                    for (dst, &src) in bits.iter_mut().zip(child_bits.iter()) {
                        *dst |= src;
                    }
                }
            }
        }
        scc_bits.push(bits);
    }
    Some((node_to_scc, scc_bits))
}

pub(super) fn extract_sorted_ids_from_bitset(bits: &[u64]) -> Vec<u32> {
    let mut out = Vec::new();
    for (word_idx, &word) in bits.iter().enumerate() {
        let mut w = word;
        let base = (word_idx * 64) as u32;
        while w != 0 {
            let tz = w.trailing_zeros();
            out.push(base + tz);
            w &= w - 1;
        }
    }
    out
}

pub(super) fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    if hay.len() < needle_lower.len() {
        return false;
    }
    hay.windows(needle_lower.len()).any(|win| {
        win.iter()
            .zip(needle_lower.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    const MAX_LEN: usize = 128;
    const CUTOFF: usize = 8;
    if a.is_ascii() && b.is_ascii() {
        let a_bytes = a.as_bytes();
        let b_bytes = b.as_bytes();
        if a_bytes.len() > MAX_LEN
            || b_bytes.len() > MAX_LEN
            || a_bytes.len().abs_diff(b_bytes.len()) > CUTOFF
        {
            return 99;
        }
        let m = b_bytes.len();
        let mut prev = [0usize; MAX_LEN + 1];
        let mut curr = [0usize; MAX_LEN + 1];
        for (j, slot) in prev.iter_mut().enumerate().take(m + 1) {
            *slot = j;
        }
        for (i, &ca) in a_bytes.iter().enumerate() {
            curr[0] = i + 1;
            let mut row_min = curr[0];
            for (j, &cb) in b_bytes.iter().enumerate() {
                let cost = usize::from(!ca.eq_ignore_ascii_case(&cb));
                let val = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
                curr[j + 1] = val;
                if val < row_min {
                    row_min = val;
                }
            }
            if row_min > CUTOFF {
                return 99;
            }
            prev[..=m].copy_from_slice(&curr[..=m]);
        }
        return prev[m];
    }
    // Unicode scalar value fallback so multibyte characters count as 1 edit instead of 3-4 bytes.
    let a_chars: Vec<char> = a.chars().take(MAX_LEN + 1).collect();
    let b_chars: Vec<char> = b.chars().take(MAX_LEN + 1).collect();
    if a_chars.len() > MAX_LEN
        || b_chars.len() > MAX_LEN
        || a_chars.len().abs_diff(b_chars.len()) > CUTOFF
    {
        return 99;
    }
    let m = b_chars.len();
    let mut prev = [0usize; MAX_LEN + 1];
    let mut curr = [0usize; MAX_LEN + 1];
    for (j, slot) in prev.iter_mut().enumerate().take(m + 1) {
        *slot = j;
    }
    for (i, &ca) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(!ca.eq_ignore_ascii_case(&cb));
            let val = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            curr[j + 1] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > CUTOFF {
            return 99;
        }
        prev[..=m].copy_from_slice(&curr[..=m]);
    }
    prev[m]
}
