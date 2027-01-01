//! Digests of the first tokens of a context: how a stored state is recognised in a new prompt.

/// 128 bits of BLAKE3. The tokens themselves are never kept in the metadata.
pub type Digest = [u8; 16];

/// Bytes of a token on the wire: an unsigned 32-bit integer, little endian.
pub const TOKEN_BYTES: usize = 4;

/// The digest of `tokens[..position]` for every one of `positions` (ascending, none past the end), in one pass.
pub fn prefixes(tokens: &[u8], positions: &[u64]) -> Vec<Digest> {
    let mut hasher = blake3::Hasher::new();
    let mut read = 0;
    positions
        .iter()
        .map(|position| {
            let end = *position as usize * TOKEN_BYTES;
            hasher.update(&tokens[read..end]);
            read = end;
            truncated(&hasher.finalize())
        })
        .collect()
}

/// What stands for a user in the metadata, so that no name or address is written there; empty for nobody.
pub fn owner(name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    truncated(&blake3::hash(name.as_bytes())).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn truncated(hash: &blake3::Hash) -> Digest {
    let mut digest = Digest::default();
    digest.copy_from_slice(&hash.as_bytes()[..16]);
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(tokens: &[u32]) -> Vec<u8> {
        tokens.iter().flat_map(|token| token.to_le_bytes()).collect()
    }

    #[test]
    fn one_pass_gives_what_each_prefix_alone_gives() {
        let tokens: Vec<u32> = (0..5_000).collect();
        let positions = [1, 2, 255, 256, 257, 4_999, 5_000];
        let together = prefixes(&bytes(&tokens), &positions);
        for (position, digest) in positions.iter().zip(&together) {
            let alone = prefixes(&bytes(&tokens[..*position as usize]), &[*position]);
            assert_eq!(alone[0], *digest, "{position}");
        }
    }

    #[test]
    fn another_token_or_another_length_gives_another_digest() {
        let first = prefixes(&bytes(&[1, 2, 3]), &[2, 3]);
        let second = prefixes(&bytes(&[1, 2, 4]), &[2, 3]);
        assert_eq!(first[0], second[0]);
        assert_ne!(first[1], second[1]);
        assert_ne!(first[0], first[1]);
    }

    #[test]
    fn an_owner_is_not_written_in_clear() {
        assert_eq!(owner(""), "");
        assert_eq!(owner("someone").len(), 32);
        assert_ne!(owner("someone"), owner("someone else"));
    }
}
