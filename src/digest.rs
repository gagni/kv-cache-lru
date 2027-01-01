//! Digests: of the first tokens of a context, which is how a stored state is recognised in a new prompt, and of blocks.

/// 128 bits of BLAKE3. The tokens themselves are never kept in the metadata.
pub type Digest = [u8; 16];

/// Bytes of a token on the wire: an unsigned 32-bit integer, little endian.
pub const TOKEN_BYTES: usize = 4;

/// Positions are filed by the tokens before the last multiple of this one: a prompt looks at its own files only.
pub const FILE: u64 = 1024;

pub fn of(bytes: &[u8]) -> Digest {
    truncated(&blake3::hash(bytes))
}

/// The tokens of a context, read once; the digest of any number of them is then cheap.
pub struct Prefixes<'a> {
    tokens: &'a [u8],
    /// What was read before each multiple of `FILE`.
    marks: Vec<blake3::Hasher>,
}

impl<'a> Prefixes<'a> {
    pub fn new(tokens: &'a [u8]) -> Prefixes<'a> {
        let mut hasher = blake3::Hasher::new();
        let mut marks = vec![hasher.clone()];
        for file in tokens.as_chunks::<{ FILE as usize * TOKEN_BYTES }>().0 {
            marks.push(hasher.update(file).clone());
        }
        Prefixes { tokens, marks }
    }

    /// The names of the files of this context, in order.
    pub fn files(&self) -> Vec<Digest> {
        self.marks.iter().map(|mark| truncated(&mark.finalize())).collect()
    }

    /// The digest of the first `position` tokens, which must be there.
    pub fn at(&self, position: u64) -> Digest {
        let file = position / FILE;
        let rest = (file * FILE) as usize * TOKEN_BYTES..position as usize * TOKEN_BYTES;
        truncated(&self.marks[file as usize].clone().update(&self.tokens[rest]).finalize())
    }
}

/// What stands for a user in the metadata, so that no name or address is written there; empty for nobody.
pub fn owner(name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    of(name.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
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
    fn a_digest_is_the_one_of_its_tokens_alone() {
        let tokens = bytes(&(0..5_000).collect::<Vec<u32>>());
        let prefixes = Prefixes::new(&tokens);
        for position in [0, 1, 2, 255, 256, 1_023, 1_024, 1_025, 4_999, 5_000] {
            assert_eq!(prefixes.at(position), of(&tokens[..position as usize * TOKEN_BYTES]), "{position}");
        }
        assert_eq!(prefixes.files(), [0, 1, 2, 3, 4].map(|file| prefixes.at(file * FILE)));
        assert_eq!(Prefixes::new(&tokens[..1_024 * 4]).files().len(), 2, "a file that only starts");
    }

    #[test]
    fn another_token_or_another_length_gives_another_digest() {
        let (first, second) = (bytes(&[1, 2, 3]), bytes(&[1, 2, 4]));
        let (first, second) = (Prefixes::new(&first), Prefixes::new(&second));
        assert_eq!(first.at(2), second.at(2));
        assert_ne!(first.at(3), second.at(3));
        assert_ne!(first.at(2), first.at(3));
    }

    #[test]
    fn an_owner_is_not_written_in_clear() {
        assert_eq!(owner(""), "");
        assert_eq!(owner("someone").len(), 32);
        assert_ne!(owner("someone"), owner("someone else"));
    }
}
