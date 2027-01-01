//! The requests about pages: their digests and where they are go in the bodies, as numbers in little endian.

use super::{Answer, Connection, milliseconds};
use crate::digest::Digest;
use crate::log;
use crate::store::{AskPages, PutPages, Refusal};
use crate::tiers;
use crate::wire::{Fields, Frame};
use serde_json::json;

const DIGEST: usize = size_of::<Digest>();
/// A page that is kept: its digest and its bytes.
const KEPT: usize = DIGEST + 8;

impl Connection<'_> {
    pub(super) fn reserve_pages(&mut self, frame: &Frame) -> Result<Answer, Refusal> {
        let fields = &frame.fields;
        let (before, _) = split::<DIGEST>(frame).ok_or(Refusal::Invalid)?;
        let bytes = fields.number("bytes").ok_or(Refusal::Invalid)?;
        Ok(self.give(self.store.reserve_pages(fields.text("space"), before, bytes)?))
    }

    pub(super) fn commit_pages(&mut self, frame: &Frame, request: &str) -> Result<Answer, Refusal> {
        let fields = &frame.fields;
        let ticket = self.ticket(fields)?;
        let Some((before, pages)) = split::<KEPT>(frame) else {
            self.store.release(ticket);
            return Err(Refusal::Invalid);
        };
        let kept = pages.iter().filter_map(|page| Some((*page.first_chunk()?, u64::from_le_bytes(*page.last_chunk()?))));
        let put = PutPages {
            space: fields.text("space").into(),
            owner: fields.text("owner").into(),
            before: before.to_vec(),
            pages: kept.collect(),
            tokens: fields.number("tokens").unwrap_or(0),
            keep: milliseconds(fields, "keep"),
            read_seconds: fields.number("read_seconds").unwrap_or(0.0),
        };
        let (count, tokens) = (put.pages.len(), put.tokens);
        let kept_until = self.store.commit_pages(ticket, put)?;
        log::info("pages kept", json!({
            "requestId": request, "id": tiers::name(ticket), "pages": count, "tokens": tokens, "guaranteed_until": kept_until,
        }));
        let fields = Fields::default().with("id", tiers::name(ticket)).with("guaranteed_until", kept_until);
        Ok((fields, Vec::new(), None))
    }

    pub(super) fn find_pages(&self, frame: &Frame, request: &str) -> Result<Answer, Refusal> {
        let fields = &frame.fields;
        let (before, pages) = split::<DIGEST>(frame).ok_or(Refusal::Invalid)?;
        let ask = AskPages {
            space: fields.text("space").into(),
            before: before.to_vec(),
            pages: pages.to_vec(),
            tokens_per_page: fields.number("page_tokens").unwrap_or(0),
            tokens_per_second: fields.number("tokens_per_second").unwrap_or(0.0),
            keep: milliseconds(fields, "keep"),
            used: fields.text("use") == "1",
            bring: fields.text("bring") == "1",
        };
        let found = self.store.find_pages(&ask);
        if ask.used {
            log::info("pages found", json!({
                "requestId": request, "before": ask.before.len(), "pages": ask.pages.len(), "worth": found.worth,
                "wait_seconds": found.wait,
            }));
        }
        let place = |page: &Option<_>| page.map_or([0; 3], |page: crate::store::Page| [page.id, page.at, page.bytes]);
        let body = found.pages.iter().flat_map(place).flat_map(u64::to_le_bytes).collect();
        Ok((Fields::default().with("pages", found.worth).with("wait", found.wait), body, None))
    }
}

/// The digests at the start of a body, of the pages before those of the request, and what it says of each of these.
fn split<const SIZE: usize>(frame: &Frame) -> Option<(&[Digest], &[[u8; SIZE]])> {
    let before = frame.fields.number::<usize>("before").unwrap_or(0);
    let (before, pages) = frame.body.split_at_checked(before.checked_mul(DIGEST)?)?;
    let (pages, rest) = pages.as_chunks();
    rest.is_empty().then_some((before.as_chunks().0, pages))
}
