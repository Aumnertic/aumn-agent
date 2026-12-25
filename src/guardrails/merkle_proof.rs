use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::audit_event::{decode_hex_32, encode_hex};

/// RFC 6962 Certificate-Transparency-style Merkle inclusion proof proving `leaf_hash` at `leaf_index`
/// is committed inside the Merkle tree of size `tree_size` with `root_hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditInclusionProof {
    pub leaf_index: usize,
    pub tree_size: usize,
    pub leaf_hash_hex: String,
    pub audit_path_hex: Vec<String>,
    pub expected_root_hex: String,
}

/// RFC 6962 Merkle consistency proof proving that an earlier tree of `first_size` (`first_root_hex`)
/// is an exact append-only prefix of a later tree of `second_size` (`second_root_hex`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditConsistencyProof {
    pub first_size: usize,
    pub second_size: usize,
    pub first_root_hex: String,
    pub second_root_hex: String,
    pub consistency_path_hex: Vec<String>,
}

/// Domain-separated RFC 6962 binary SHA-256 Merkle tree (`0x00` leaf prefix, `0x01` internal node prefix)
/// supporting `O(log N)` inclusion proofs and append-only consistency proofs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MerkleAuditTree {
    leaf_hashes: Vec<[u8; 32]>,
}

impl MerkleAuditTree {
    pub fn new() -> Self {
        Self {
            leaf_hashes: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.leaf_hashes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.leaf_hashes.is_empty()
    }

    /// Hashes raw record data as a domain-separated Merkle leaf `SHA256(0x00 || data)` and appends it.
    pub fn append_record_bytes(&mut self, record_bytes: &[u8]) -> (usize, [u8; 32]) {
        let leaf = hash_leaf(record_bytes);
        let idx = self.leaf_hashes.len();
        self.leaf_hashes.push(leaf);
        (idx, leaf)
    }

    /// Appends an already domain-separated leaf hash directly (used when rehydrating from SQLite/JSONL storage).
    pub fn push_prehashed_leaf(&mut self, leaf_hash: [u8; 32]) -> usize {
        let idx = self.leaf_hashes.len();
        self.leaf_hashes.push(leaf_hash);
        idx
    }

    pub fn leaf_hash(&self, index: usize) -> Option<[u8; 32]> {
        self.leaf_hashes.get(index).copied()
    }

    /// Computes the RFC 6962 Merkle Tree Hash `MTH(D[0..n])`.
    pub fn root_hash(&self) -> [u8; 32] {
        self.root_at_size(self.leaf_hashes.len())
    }

    pub fn root_hash_hex(&self) -> String {
        encode_hex(&self.root_hash())
    }

    pub fn root_at_size(&self, size: usize) -> [u8; 32] {
        let clamped = size.min(self.leaf_hashes.len());
        mth(&self.leaf_hashes[..clamped])
    }

    /// Generates an RFC 6962 `PATH(m, D[n])` inclusion proof for `leaf_index` in `0..tree_size`.
    pub fn generate_inclusion_proof(
        &self,
        leaf_index: usize,
        tree_size: usize,
    ) -> Option<AuditInclusionProof> {
        if tree_size > self.leaf_hashes.len() || leaf_index >= tree_size || tree_size == 0 {
            return None;
        }
        let mut path = Vec::new();
        build_audit_path(leaf_index, &self.leaf_hashes[..tree_size], &mut path);
        let root = mth(&self.leaf_hashes[..tree_size]);
        Some(AuditInclusionProof {
            leaf_index,
            tree_size,
            leaf_hash_hex: encode_hex(&self.leaf_hashes[leaf_index]),
            audit_path_hex: path.iter().map(|h| encode_hex(h)).collect(),
            expected_root_hex: encode_hex(&root),
        })
    }

    /// Cryptographically verifies an `AuditInclusionProof` against `trusted_root_hex` (RFC 6962 Section 2.1.1).
    pub fn verify_inclusion_proof(proof: &AuditInclusionProof, trusted_root_hex: &str) -> bool {
        if proof.tree_size == 0
            || proof.leaf_index >= proof.tree_size
            || proof.expected_root_hex != trusted_root_hex
        {
            return false;
        }
        let Some(mut fn_hash) = decode_hex_32(&proof.leaf_hash_hex) else {
            return false;
        };
        let Some(expected_root) = decode_hex_32(trusted_root_hex) else {
            return false;
        };

        let mut fn_idx = proof.leaf_index;
        let mut sn = proof.tree_size - 1;

        for sibling_hex in &proof.audit_path_hex {
            let Some(sibling) = decode_hex_32(sibling_hex) else {
                return false;
            };
            if sn == 0 {
                return false;
            }
            if fn_idx & 1 == 1 || fn_idx == sn {
                fn_hash = hash_children(&sibling, &fn_hash);
                if fn_idx & 1 == 0 {
                    while fn_idx & 1 == 0 && fn_idx != 0 {
                        fn_idx >>= 1;
                        sn >>= 1;
                    }
                }
            } else {
                fn_hash = hash_children(&fn_hash, &sibling);
            }
            fn_idx >>= 1;
            sn >>= 1;
        }

        sn == 0 && fn_hash == expected_root
    }

    /// Generates an RFC 6962 `SUBPROOF(m, D[n], true)` append-only consistency proof for `1 <= first_size <= second_size`.
    pub fn generate_consistency_proof(
        &self,
        first_size: usize,
        second_size: usize,
    ) -> Option<AuditConsistencyProof> {
        if first_size == 0
            || first_size > second_size
            || second_size > self.leaf_hashes.len()
        {
            return None;
        }
        let mut path = Vec::new();
        build_subproof(
            first_size,
            &self.leaf_hashes[..second_size],
            true,
            &mut path,
        );
        Some(AuditConsistencyProof {
            first_size,
            second_size,
            first_root_hex: encode_hex(&mth(&self.leaf_hashes[..first_size])),
            second_root_hex: encode_hex(&mth(&self.leaf_hashes[..second_size])),
            consistency_path_hex: path.iter().map(|h| encode_hex(h)).collect(),
        })
    }

    /// Cryptographically verifies an RFC 6962 consistency proof between two tree heads (RFC 6962 Section 2.1.2).
    pub fn verify_consistency_proof(proof: &AuditConsistencyProof) -> bool {
        if proof.first_size == 0 || proof.first_size > proof.second_size {
            return false;
        }
        let Some(first_root) = decode_hex_32(&proof.first_root_hex) else {
            return false;
        };
        let Some(second_root) = decode_hex_32(&proof.second_root_hex) else {
            return false;
        };
        if proof.first_size == proof.second_size {
            return proof.consistency_path_hex.is_empty() && first_root == second_root;
        }

        let mut nodes = Vec::with_capacity(proof.consistency_path_hex.len() + 1);
        if proof.first_size.is_power_of_two() {
            nodes.push(first_root);
        }
        for h_hex in &proof.consistency_path_hex {
            let Some(h) = decode_hex_32(h_hex) else {
                return false;
            };
            nodes.push(h);
        }
        if nodes.is_empty() {
            return false;
        }

        let mut fn_idx = proof.first_size - 1;
        let mut sn = proof.second_size - 1;
        while fn_idx & 1 == 1 {
            fn_idx >>= 1;
            sn >>= 1;
        }

        let mut fr = nodes[0];
        let mut sr = nodes[0];
        for &c in &nodes[1..] {
            if sn == 0 {
                return false;
            }
            if fn_idx & 1 == 1 || fn_idx == sn {
                fr = hash_children(&c, &fr);
                sr = hash_children(&c, &sr);
                if fn_idx & 1 == 0 {
                    while fn_idx & 1 == 0 && fn_idx != 0 {
                        fn_idx >>= 1;
                        sn >>= 1;
                    }
                }
            } else {
                sr = hash_children(&sr, &c);
            }
            fn_idx >>= 1;
            sn >>= 1;
        }
        sn == 0 && fr == first_root && sr == second_root
    }
}

pub fn hash_leaf(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0x00]);
    h.update(data);
    let res = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

pub fn hash_children(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0x01]);
    h.update(left);
    h.update(right);
    let res = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn largest_power_of_two_less_than(n: usize) -> usize {
    debug_assert!(n > 1);
    let p = (n - 1).ilog2();
    1usize << p
}

fn mth(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves.len() {
        0 => {
            let h = Sha256::new();
            let res = h.finalize();
            let mut out = [0u8; 32];
            out.copy_from_slice(&res);
            out
        }
        1 => leaves[0],
        n => {
            let k = largest_power_of_two_less_than(n);
            let left = mth(&leaves[..k]);
            let right = mth(&leaves[k..]);
            hash_children(&left, &right)
        }
    }
}

fn build_audit_path(m: usize, leaves: &[[u8; 32]], out: &mut Vec<[u8; 32]>) {
    let n = leaves.len();
    if n <= 1 {
        return;
    }
    let k = largest_power_of_two_less_than(n);
    if m < k {
        build_audit_path(m, &leaves[..k], out);
        out.push(mth(&leaves[k..]));
    } else {
        build_audit_path(m - k, &leaves[k..], out);
        out.push(mth(&leaves[..k]));
    }
}

fn build_subproof(m: usize, leaves: &[[u8; 32]], is_complete: bool, out: &mut Vec<[u8; 32]>) {
    let n = leaves.len();
    if m == n {
        if !is_complete {
            out.push(mth(leaves));
        }
        return;
    }
    let k = largest_power_of_two_less_than(n);
    if m <= k {
        build_subproof(m, &leaves[..k], is_complete, out);
        out.push(mth(&leaves[k..]));
    } else {
        build_subproof(m - k, &leaves[k..], false, out);
        out.push(mth(&leaves[..k]));
    }
}
