use crate::code_intel::patch::types::DiffLine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Computes a Shortest Edit Script (SES) over line slices using Eugene Myers' `O(ND)` algorithm.
pub fn myers_diff_lines<T: PartialEq>(old: &[T], new: &[T]) -> Vec<EditOp> {
    // Trim common prefix and suffix first so unchanged file heads/tails cost O(N) instead of O(ND).
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > prefix && new_end > prefix && old[old_end - 1] == new[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for i in 0..prefix {
        ops.push(EditOp::Equal(i, i));
    }

    let mid_ops = myers_core(&old[prefix..old_end], &new[prefix..new_end]);
    for op in mid_ops {
        match op {
            EditOp::Equal(i, j) => ops.push(EditOp::Equal(prefix + i, prefix + j)),
            EditOp::Delete(i) => ops.push(EditOp::Delete(prefix + i)),
            EditOp::Insert(j) => ops.push(EditOp::Insert(prefix + j)),
        }
    }

    let suffix_len = old.len() - old_end;
    for k in 0..suffix_len {
        ops.push(EditOp::Equal(old_end + k, new_end + k));
    }
    ops
}

fn myers_core<T: PartialEq>(a: &[T], b: &[T]) -> Vec<EditOp> {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n == 0 {
        return (0..m).map(EditOp::Insert).collect();
    }
    if m == 0 {
        return (0..n).map(EditOp::Delete).collect();
    }

    let max_d = n + m;
    let offset = max_d;
    let mut v = vec![0usize; 2 * max_d + 3];
    let mut trace: Vec<Vec<usize>> = Vec::new();

    'outer: for d in 0..=max_d {
        trace.push(v.clone());
        let mut k = -(d as isize);
        while k <= d as isize {
            let k_idx = (k + offset as isize) as usize;
            let mut x = if k == -(d as isize)
                || (k != d as isize && v[k_idx - 1] < v[k_idx + 1])
            {
                v[k_idx + 1]
            } else {
                v[k_idx - 1] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[k_idx] = x;
            if x >= n && y >= m {
                break 'outer;
            }
            k += 2;
        }
    }

    // Backtrack through saved `v` vectors to reconstruct the exact edit path.
    let mut x = n;
    let mut y = m;
    let mut rev_ops = Vec::with_capacity(n + m);

    for d in (1..trace.len()).rev() {
        let prev_v = &trace[d];
        let k = x as isize - y as isize;
        let d_isize = d as isize;
        let k_idx = (k + offset as isize) as usize;

        let prev_k = if k == -d_isize || (k != d_isize && prev_v[k_idx - 1] < prev_v[k_idx + 1]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev_v[(prev_k + offset as isize) as usize];
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(x, y));
        }
        if x > prev_x {
            x -= 1;
            rev_ops.push(EditOp::Delete(x));
        } else if y > prev_y {
            y -= 1;
            rev_ops.push(EditOp::Insert(y));
        }
    }

    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(EditOp::Equal(x, y));
    }
    while x > 0 {
        x -= 1;
        rev_ops.push(EditOp::Delete(x));
    }
    while y > 0 {
        y -= 1;
        rev_ops.push(EditOp::Insert(y));
    }

    rev_ops.reverse();
    rev_ops
}

/// Converts Myers edit operations into `DiffLine` entries.
pub fn diff_lines_detailed(old: &[String], new: &[String]) -> Vec<DiffLine> {
    myers_diff_lines(old, new)
        .into_iter()
        .map(|op| match op {
            EditOp::Equal(i, _) => DiffLine::Context(old[i].clone()),
            EditOp::Delete(i) => DiffLine::Remove(old[i].clone()),
            EditOp::Insert(j) => DiffLine::Add(new[j].clone()),
        })
        .collect()
}

/// Normalized UTF-8 character-level Levenshtein similarity in `[0.0, 1.0]`.
pub fn char_levenshtein_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let max_len = a_chars.len().max(b_chars.len());
    if max_len == 0 {
        return 1.0;
    }
    if a_chars.is_empty() || b_chars.is_empty() {
        return 0.0;
    }

    // Ensure `short` is the shorter slice for O(min(N, M)) memory.
    let (short, long) = if a_chars.len() <= b_chars.len() {
        (&a_chars, &b_chars)
    } else {
        (&b_chars, &a_chars)
    };

    let mut prev: Vec<usize> = (0..=short.len()).collect();
    let mut curr = vec![0usize; short.len() + 1];

    for (i, &lc) in long.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &sc) in short.iter().enumerate() {
            let cost = usize::from(lc != sc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev[short.len()];
    1.0 - (dist as f64 / max_len as f64)
}

/// Computes normalized structural similarity in `[0.0, 1.0]` between a search block and a candidate buffer window.
///
/// Combines line-level dynamic programming alignment with character-level Levenshtein similarity
/// on trimmed lines so minor identifier typos, indentation drift, or 1-line insertions/deletions
/// degrade smoothly while distinct code blocks score low.
pub fn block_similarity(needle: &[String], window: &[String]) -> f64 {
    if needle.is_empty() && window.is_empty() {
        return 1.0;
    }
    if needle.is_empty() || window.is_empty() {
        return 0.0;
    }

    let n = needle.len();
    let m = window.len();
    let mut dp = vec![0.0f64; m + 1];
    let mut next_dp = vec![0.0f64; m + 1];
    let gap_penalty = 0.65f64;

    for j in 1..=m {
        dp[j] = -(j as f64) * gap_penalty;
    }

    for (i, n_line) in needle.iter().enumerate() {
        next_dp[0] = -((i + 1) as f64) * gap_penalty;
        let nt = n_line.trim();
        for (j, w_line) in window.iter().enumerate() {
            let wt = w_line.trim();
            let line_sim = if nt.is_empty() && wt.is_empty() {
                1.0
            } else if nt.is_empty() || wt.is_empty() {
                0.15
            } else {
                char_levenshtein_similarity(nt, wt)
            };
            // Map line_sim in [0, 1] to match reward in [-0.7, +1.0].
            let match_score = dp[j] + (1.7 * line_sim - 0.7);
            let del_score = dp[j + 1] - gap_penalty;
            let ins_score = next_dp[j] - gap_penalty;
            next_dp[j + 1] = match_score.max(del_score).max(ins_score);
        }
        std::mem::swap(&mut dp, &mut next_dp);
    }

    let raw = dp[m];
    let denom = n.max(m) as f64;
    (raw / denom).clamp(0.0, 1.0)
}
