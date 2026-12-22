//! The page journal of ADR 0008 (issue #1266): heap pages that a power
//! failure tears are put back to their last flushed image.
//!
//! `relvar-storage-core/src/page_journal.rs` (`JournaledDevice`) runs this
//! protocol; `page_journal::tests::prop_every_page_recovers_whole` checks
//! the runtime against the theorem below on random histories, and DST
//! (`relvar-storage/tests/dst.rs`, the torn-page profiles) runs it under
//! the real engine.
//!
//! Pages are independent (an entry, a write and a repair each name one
//! page; a flush ends the epoch of every page at once), so the model is one
//! page. Its state is the medium, the writes the OS has not flushed, the
//! journal entries naming the page that are durable, and the device's
//! epoch. Two ghost fields record what the theorem talks about: the image
//! at the last successful flush (`flushed`), and every image written since
//! (`since`).
//!
//! What this proves:
//!
//! - `theorem_crash_then_repair_is_whole`: from any reachable state, after
//!   any crash (each pending write lost, kept or torn) and the repair at
//!   open, the page is whole, and it is either its image at the last
//!   successful flush or an image written since. What the last checkpoint
//!   left on the page is not lost (it was flushed before the log was
//!   truncated; later committed changes are redone from the log,
//!   `redo.rs`), and no image appears that nobody wrote.
//! - `lemma_untouched_page_is_kept`: a page with no write in flight is not
//!   changed by a crash or the repair, whatever stale entries the journal
//!   holds.
//! - `lemma_newest_is_flushed`: the entry the repair picks (highest epoch)
//!   holds the flushed image, however many older entries survive.
//! - Every step keeps the invariant `inv`: journaling, a write (which
//!   requires the page to be journaled this epoch), a successful flush, a
//!   failed flush that keeps or (Linux `fsync`) drops dirty data, a journal
//!   batch that a crash cut short, sealing the journal, and recovery
//!   itself.
use vstd::prelude::*;

verus! {

/// A page image: whole (some image a single write produced, or zeros) or
/// torn (fails its checksum).
pub enum Img {
    Whole(int),
    Torn,
}

/// A durable journal entry naming the page.
pub struct Entry {
    pub epoch: nat,
    pub image: Img,
}

/// One page of a `JournaledDevice`.
pub struct Page {
    /// What the medium holds.
    pub durable: Img,
    /// Writes handed to the inner device and not flushed, in order.
    pub pending: Seq<Img>,
    /// Durable journal entries for this page, in journal order.
    pub entries: Seq<Entry>,
    /// The device's epoch.
    pub epoch: nat,
    /// Whether the page's before-image is durable in the journal this
    /// epoch (`JournaledDevice::journaled`).
    pub journaled: bool,
    /// Ghost: the page at the last successful flush.
    pub flushed: Img,
    /// Ghost: every image written to the inner device since.
    pub since: Set<Img>,
}

pub open spec fn is_whole(i: Img) -> bool {
    match i {
        Img::Whole(_) => true,
        Img::Torn => false,
    }
}

/// The highest epoch among `e`, or -1.
pub open spec fn newest_epoch(e: Seq<Entry>) -> int
    decreases e.len(),
{
    if e.len() == 0 {
        -1
    } else {
        let rest = newest_epoch(e.drop_last());
        if e.last().epoch >= rest { e.last().epoch as int } else { rest }
    }
}

/// The image the repair restores: the last entry with the highest epoch
/// (`JournaledDevice::read_journal`).
pub open spec fn newest_image(e: Seq<Entry>) -> Img
    decreases e.len(),
{
    if e.len() == 0 {
        Img::Whole(0)
    } else if e.last().epoch >= newest_epoch(e.drop_last()) {
        e.last().image
    } else {
        newest_image(e.drop_last())
    }
}

pub open spec fn inv(s: Page) -> bool {
    &&& is_whole(s.durable)
    &&& is_whole(s.flushed)
    // No entry from the future.
    &&& forall|i: int| 0 <= i < s.entries.len() ==> #[trigger] s.entries[i].epoch <= s.epoch
    // This epoch's entries hold the flushed image.
    &&& forall|i: int|
        0 <= i < s.entries.len() && #[trigger] s.entries[i].epoch == s.epoch
            ==> s.entries[i].image == s.flushed
    // Journaled: an entry of this epoch is durable.
    &&& s.journaled ==> exists|i: int| 0 <= i < s.entries.len() && #[trigger] s.entries[i].epoch == s.epoch
    // Nothing reaches the inner device before the page is journaled.
    &&& !s.journaled ==> s.pending.len() == 0 && s.durable == s.flushed
    &&& forall|i: int| 0 <= i < s.pending.len() ==> #[trigger] s.since.contains(s.pending[i])
    &&& forall|i: int| 0 <= i < s.pending.len() ==> is_whole(#[trigger] s.pending[i])
    &&& s.durable == s.flushed || s.since.contains(s.durable)
    &&& forall|x: Img| #[trigger] s.since.contains(x) ==> is_whole(x)
}

/// A device just opened on a page that holds `image`, with journal `e`
/// left from earlier sessions: the epoch starts above every entry.
pub open spec fn opened(image: Img, e: Seq<Entry>) -> Page {
    Page {
        durable: image,
        pending: Seq::empty(),
        entries: e,
        epoch: (newest_epoch(e) + 1) as nat,
        journaled: false,
        flushed: image,
        since: Set::empty(),
    }
}

// ----- Steps -----

/// The journal batch: the before-image (what the OS shows, which is the
/// medium since nothing was written this epoch) goes to the journal with
/// the current epoch, and the journal is flushed.
pub open spec fn journal(s: Page) -> Page {
    Page { entries: s.entries.push(Entry { epoch: s.epoch, image: s.durable }), journaled: true, ..s }
}

/// A journal batch a crash or failed flush cut short: the entry may have
/// reached the medium, but the device does not count the page as
/// journaled, so it writes nothing to the inner device.
pub open spec fn journal_cut_short(s: Page) -> Page {
    Page { entries: s.entries.push(Entry { epoch: s.epoch, image: s.durable }), ..s }
}

/// A write handed to the inner device.
pub open spec fn write(s: Page, v: int) -> Page {
    Page { pending: s.pending.push(Img::Whole(v)), since: s.since.insert(Img::Whole(v)), ..s }
}

/// What the OS shows: the last pending write, else the medium.
pub open spec fn view(s: Page) -> Img {
    if s.pending.len() == 0 { s.durable } else { s.pending.last() }
}

/// A successful flush: the page is durable, a new epoch starts.
pub open spec fn flush_ok(s: Page) -> Page {
    Page {
        durable: view(s),
        pending: Seq::empty(),
        epoch: s.epoch + 1,
        journaled: false,
        flushed: view(s),
        since: Set::empty(),
        ..s
    }
}

/// A failed flush that drops dirty data, as Linux does: some pending
/// writes reached the medium (the last of them, `k`, wins), or none.
/// Linux goes on showing readers the dropped image, and a later flush
/// succeeds without writing it, so the runtime takes no further step from
/// here: the device refuses every operation until it is reopened
/// (`JournalError::LostWrites`, issue #1274), which is a crash and a repair.
pub open spec fn flush_dropped(s: Page, k: Option<nat>) -> Page {
    Page {
        durable: match k {
            Some(i) => if i < s.pending.len() { s.pending[i as int] } else { s.durable },
            None => s.durable,
        },
        pending: Seq::empty(),
        ..s
    }
}

/// Sealing the journal once nothing is in flight: every entry is at or
/// below the epoch that just ended, so the seal makes them all stale, which
/// for the repair is the same as removing them. A crash may lose the seal;
/// then this step simply did not happen.
pub open spec fn reclaim(s: Page) -> Page {
    Page { entries: Seq::empty(), ..s }
}

/// What a crash does to the page: its pending writes are lost, one of
/// them is kept (the last that reached the medium whole), or the page
/// tears.
pub enum Fate {
    Lost,
    Kept(nat),
    Torn,
}

pub open spec fn crash(s: Page, f: Fate) -> Img {
    if s.pending.len() == 0 {
        s.durable
    } else {
        match f {
            Fate::Lost => s.durable,
            Fate::Kept(i) => if i < s.pending.len() { s.pending[i as int] } else { s.durable },
            Fate::Torn => Img::Torn,
        }
    }
}

/// The repair at open (`JournaledDevice::open`).
pub open spec fn repair(image: Img, e: Seq<Entry>) -> Img {
    if is_whole(image) { image } else { newest_image(e) }
}

// ----- Proofs -----

/// The repair's pick: when every entry is at most epoch `n`, some entry
/// is at `n` and every entry at `n` holds `x`, the newest image is `x`.
pub proof fn lemma_newest_is_flushed(e: Seq<Entry>, n: nat, x: Img)
    requires
        forall|i: int| 0 <= i < e.len() ==> #[trigger] e[i].epoch <= n,
        forall|i: int| 0 <= i < e.len() && #[trigger] e[i].epoch == n ==> e[i].image == x,
        exists|i: int| 0 <= i < e.len() && #[trigger] e[i].epoch == n,
    ensures
        newest_epoch(e) == n,
        newest_image(e) == x,
    decreases e.len(),
{
    lemma_newest_epoch_bounded(e, n);
    let rest = e.drop_last();
    let last = e.last();
    assert(forall|i: int| 0 <= i < rest.len() ==> rest[i] == e[i]);
    if last.epoch == n {
        assert(e[e.len() - 1] == last);
    } else {
        let w = choose|i: int| 0 <= i < e.len() && #[trigger] e[i].epoch == n;
        assert(w != e.len() - 1);
        assert(rest[w].epoch == n);
        assert(forall|i: int| 0 <= i < rest.len() ==> #[trigger] rest[i].epoch <= n) by {
            assert forall|i: int| 0 <= i < rest.len() implies #[trigger] rest[i].epoch <= n by {
                assert(rest[i] == e[i]);
            }
        }
        assert(forall|i: int| 0 <= i < rest.len() && #[trigger] rest[i].epoch == n ==> rest[i].image == x) by {
            assert forall|i: int| 0 <= i < rest.len() && #[trigger] rest[i].epoch == n implies rest[i].image == x by {
                assert(rest[i] == e[i]);
            }
        }
        lemma_newest_is_flushed(rest, n, x);
        assert(e[e.len() - 1].epoch <= n);
    }
}

/// Every entry at most `n`: so is the newest epoch.
pub proof fn lemma_newest_epoch_bounded(e: Seq<Entry>, n: nat)
    requires
        forall|i: int| 0 <= i < e.len() ==> #[trigger] e[i].epoch <= n,
    ensures
        newest_epoch(e) <= n,
    decreases e.len(),
{
    if e.len() > 0 {
        let rest = e.drop_last();
        assert forall|i: int| 0 <= i < rest.len() implies #[trigger] rest[i].epoch <= n by {
            assert(rest[i] == e[i]);
        }
        lemma_newest_epoch_bounded(rest, n);
        assert(e[e.len() - 1].epoch <= n);
    }
}

/// Every entry is at most the newest epoch.
pub proof fn lemma_entries_below_newest(e: Seq<Entry>)
    ensures
        forall|i: int| 0 <= i < e.len() ==> #[trigger] e[i].epoch <= newest_epoch(e),
    decreases e.len(),
{
    if e.len() > 0 {
        let rest = e.drop_last();
        lemma_entries_below_newest(rest);
        assert forall|i: int| 0 <= i < e.len() implies #[trigger] e[i].epoch <= newest_epoch(e) by {
            if i < e.len() - 1 {
                assert(rest[i] == e[i]);
            }
        }
    }
}

/// A freshly opened device satisfies the invariant, whatever its journal.
pub proof fn lemma_opened_inv(v: int, e: Seq<Entry>)
    ensures
        inv(opened(Img::Whole(v), e)),
{
    lemma_entries_below_newest(e);
    let s = opened(Img::Whole(v), e);
    assert forall|i: int| 0 <= i < s.entries.len() implies #[trigger] s.entries[i].epoch <= s.epoch by {}
    assert forall|i: int| 0 <= i < s.entries.len() && #[trigger] s.entries[i].epoch == s.epoch
        implies s.entries[i].image == s.flushed by {}
}

pub proof fn lemma_journal_inv(s: Page)
    requires
        inv(s),
        !s.journaled,
    ensures
        inv(journal(s)),
{
    let t = journal(s);
    let n = s.entries.len() as int;
    assert(t.entries[n].epoch == t.epoch);
    assert forall|i: int| 0 <= i < t.entries.len() implies #[trigger] t.entries[i].epoch <= t.epoch by {
        if i < n {
            assert(t.entries[i] == s.entries[i]);
        }
    }
    assert forall|i: int| 0 <= i < t.entries.len() && #[trigger] t.entries[i].epoch == t.epoch
        implies t.entries[i].image == t.flushed by {
        if i < n {
            assert(t.entries[i] == s.entries[i]);
        }
    }
}

pub proof fn lemma_journal_cut_short_inv(s: Page)
    requires
        inv(s),
        !s.journaled,
    ensures
        inv(journal_cut_short(s)),
{
    let t = journal_cut_short(s);
    let n = s.entries.len() as int;
    assert forall|i: int| 0 <= i < t.entries.len() implies #[trigger] t.entries[i].epoch <= t.epoch by {
        if i < n {
            assert(t.entries[i] == s.entries[i]);
        }
    }
    assert forall|i: int| 0 <= i < t.entries.len() && #[trigger] t.entries[i].epoch == t.epoch
        implies t.entries[i].image == t.flushed by {
        if i < n {
            assert(t.entries[i] == s.entries[i]);
        }
    }
}

pub proof fn lemma_write_inv(s: Page, v: int)
    requires
        inv(s),
        s.journaled,
    ensures
        inv(write(s, v)),
{
    let t = write(s, v);
    let n = s.pending.len() as int;
    assert forall|i: int| 0 <= i < t.pending.len() implies #[trigger] t.since.contains(t.pending[i]) by {
        if i < n {
            assert(t.pending[i] == s.pending[i]);
        }
    }
    assert forall|i: int| 0 <= i < t.pending.len() implies is_whole(#[trigger] t.pending[i]) by {
        if i < n {
            assert(t.pending[i] == s.pending[i]);
        }
    }
}

pub proof fn lemma_view_whole(s: Page)
    requires
        inv(s),
    ensures
        is_whole(view(s)),
{
    if s.pending.len() > 0 {
        assert(is_whole(s.pending[s.pending.len() - 1]));
    }
}

pub proof fn lemma_flush_ok_inv(s: Page)
    requires
        inv(s),
    ensures
        inv(flush_ok(s)),
{
    lemma_view_whole(s);
    let t = flush_ok(s);
    assert forall|i: int| 0 <= i < t.entries.len() implies #[trigger] t.entries[i].epoch <= t.epoch by {
        assert(s.entries[i].epoch <= s.epoch);
    }
    assert forall|i: int| 0 <= i < t.entries.len() && #[trigger] t.entries[i].epoch == t.epoch
        implies t.entries[i].image == t.flushed by {
        assert(s.entries[i].epoch <= s.epoch);
    }
}

pub proof fn lemma_flush_dropped_inv(s: Page, k: Option<nat>)
    requires
        inv(s),
    ensures
        inv(flush_dropped(s, k)),
{
    let t = flush_dropped(s, k);
    match k {
        Some(i) => {
            if i < s.pending.len() {
                assert(s.since.contains(s.pending[i as int]));
                assert(is_whole(s.pending[i as int]));
            }
        },
        None => {},
    }
    if !s.journaled {
        assert(s.pending.len() == 0);
    }
}

pub proof fn lemma_reclaim_inv(s: Page)
    requires
        inv(s),
        !s.journaled,
    ensures
        inv(reclaim(s)),
{
}

/// The theorem: whatever a crash does, the repair leaves the page whole
/// and holding its flushed image or an image written since.
pub proof fn theorem_crash_then_repair_is_whole(s: Page, f: Fate)
    requires
        inv(s),
    ensures
        is_whole(repair(crash(s, f), s.entries)),
        repair(crash(s, f), s.entries) == s.flushed
            || s.since.contains(repair(crash(s, f), s.entries)),
{
    let c = crash(s, f);
    if s.pending.len() > 0 {
        assert(s.journaled);
        match f {
            Fate::Kept(i) => {
                if i < s.pending.len() {
                    assert(s.since.contains(s.pending[i as int]));
                    assert(is_whole(s.pending[i as int]));
                }
            },
            Fate::Lost => {},
            Fate::Torn => {
                lemma_newest_is_flushed(s.entries, s.epoch, s.flushed);
            },
        }
    }
}

/// A page with nothing in flight comes through a crash and the repair
/// unchanged, whatever entries the journal holds.
pub proof fn lemma_untouched_page_is_kept(s: Page, f: Fate)
    requires
        inv(s),
        s.pending.len() == 0,
    ensures
        repair(crash(s, f), s.entries) == s.durable,
{
}

/// Recovery itself keeps the invariant: the repaired page, with the
/// journal as the crash left it, is a freshly opened device.
pub proof fn lemma_recovery_inv(s: Page, f: Fate)
    requires
        inv(s),
    ensures
        inv(opened(repair(crash(s, f), s.entries), s.entries)),
{
    theorem_crash_then_repair_is_whole(s, f);
    let r = repair(crash(s, f), s.entries);
    match r {
        Img::Whole(v) => lemma_opened_inv(v, s.entries),
        Img::Torn => {},
    }
}

} // verus!
