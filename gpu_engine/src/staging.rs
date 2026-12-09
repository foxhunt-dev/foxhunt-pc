//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). Arenas are only ever added: one made by a
//! thread that another thread's arena overtook meanwhile is a spare.
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 16 << 20;
/// Arena size as `usize` for background reaper byte accounting.
pub(crate) const ARENA_BYTES: usize = ARENA as usize;
/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 4 << 20;

/// Upload memory cut for one upload without cloning an arena's COM resource:
/// `own_buffer` is `Some` only for standalone >4 MiB uploads (`arena.is_none()`).
/// Callers resolve arena indices once per batch via [`Staging::arena_buffers`].
pub(crate) struct IndexedPiece {
    pub(crate) own_buffer: Option<ID3D12Resource>,
    pub(crate) offset: u64,
    pub(crate) data: *mut u8,
    pub(crate) arena: Option<usize>,
}

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// One arena of upload memory.
struct Arena {
    buffer: ID3D12Resource,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
}

/// A user's arenas. Slots are `Option<Arena>` so idle arenas can be
/// released by [`Staging::trim_idle`] and reused later without shifting
/// indices held by in-flight [`Piece`] or [`IndexedPiece`] entries.
pub(crate) struct Staging {
    arenas: Vec<Option<Arena>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl Send for Staging {}

impl Staging {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Staging {
        Staging { arenas: Vec::new(), current: None, name, made }
    }

    /// Inserts `arena` into the first empty slot (or appends) and returns its
    /// stable slot index.
    fn insert_arena(&mut self, arena: Arena) -> usize {
        if let Some(i) = self.arenas.iter().position(Option::is_none) {
            self.arenas[i] = Some(arena);
            i
        } else {
            self.arenas.push(Some(arena));
            self.arenas.len() - 1
        }
    }

    fn current_has_room(&self, piece: u64) -> bool {
        self.current
            .and_then(|i| self.arenas.get(i).and_then(Option::as_ref))
            .is_some_and(|a| a.used + piece <= ARENA)
    }

    fn find_free(&self, finished: u64) -> Option<usize> {
        let current = self.current;
        self.arenas
            .iter()
            .enumerate()
            .position(|(i, slot)| Some(i) != current && slot.as_ref().is_some_and(|a| a.waiting == 0 && a.sent_in <= finished))
    }

    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.current_has_room(piece) {
            let finished = crate::host::finished();
            let Some(i) = self.find_free(finished) else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().expect("free arena exists").used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(Piece { buffer: made.buffer, offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        let idx = self.insert_arena(Arena { buffer: made.buffer, data: made.data, used: 0, waiting: 0, sent_in: 0 });
        let piece = len.max(1).next_multiple_of(16);
        if !self.current_has_room(piece) {
            self.current = Some(idx);
        }
        Ok(self.cut_current(piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    /// A piece of `piece` bytes (on 16) from the current arena, which has
    /// room for it.
    fn cut_current(&mut self, piece: u64) -> Piece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().expect("current arena exists");
        let at = a.used;
        a.used += piece;
        a.waiting += 1;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        Piece { buffer: a.buffer.clone(), offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// Zero-COM-clone variant of [`Staging::cut_from`] for high-frequency
    /// callers (`crate::heapfeed`): arena pieces skip `AddRef`/`Release` per
    /// write and resolve arena buffers once per submission via [`Staging::arena_buffers`].
    pub(crate) fn cut_from_indexed(&mut self, len: u64, made: &mut Option<Made>) -> Result<IndexedPiece, Want> {
        match made.take().map(|m| self.cut_with_indexed(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut_indexed(len)
            }
            None => self.cut_indexed(len),
        }
    }

    fn cut_indexed(&mut self, len: u64) -> Result<IndexedPiece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.current_has_room(piece) {
            let finished = crate::host::finished();
            let Some(i) = self.find_free(finished) else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().expect("free arena exists").used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current_indexed(piece))
    }

    fn cut_with_indexed(&mut self, len: u64, made: Made) -> Result<IndexedPiece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(IndexedPiece { own_buffer: Some(made.buffer), offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        let idx = self.insert_arena(Arena { buffer: made.buffer, data: made.data, used: 0, waiting: 0, sent_in: 0 });
        let piece = len.max(1).next_multiple_of(16);
        if !self.current_has_room(piece) {
            self.current = Some(idx);
        }
        Ok(self.cut_current_indexed(piece))
    }

    fn cut_current_indexed(&mut self, piece: u64) -> IndexedPiece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().expect("current arena exists");
        let at = a.used;
        a.used += piece;
        a.waiting += 1;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        IndexedPiece { own_buffer: None, offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// Clones the live arena buffers once per submission batch (typically 2-4 arenas),
    /// preserving slot indices across trimmed `None` entries.
    #[allow(dead_code)]
    pub(crate) fn arena_buffers(&self) -> Vec<Option<ID3D12Resource>> {
        self.arenas.iter().map(|slot| slot.as_ref().map(|a| a.buffer.clone())).collect()
    }

    /// Marks every arena with waiting pieces as taken by submission `number` and
    /// clones ONLY those active arenas' buffers (preserving slot indices).
    /// Replaces O(copies) per-entry `taken_many()` loops and avoids COM AddRef/Release
    /// on idle arenas.
    pub(crate) fn take_all_waiting_and_buffers(&mut self, number: u64) -> Vec<Option<ID3D12Resource>> {
        self.arenas
            .iter_mut()
            .map(|slot| {
                let a = slot.as_mut()?;
                if a.waiting == 0 {
                    return None;
                }
                a.waiting = 0;
                a.sent_in = a.sent_in.max(number);
                Some(a.buffer.clone())
            })
            .collect()
    }

    /// Releases idle arenas above `keep_max` whose last submission finished at
    /// least `idle_subs` submissions ago. Returns the detached buffers so the
    /// caller can drop/reap them outside the staging lock.
    pub(crate) fn trim_idle(&mut self, keep_max: usize, idle_subs: u64) -> Vec<ID3D12Resource> {
        let finished = crate::host::finished();
        let mut live = self.arenas.iter().filter(|s| s.is_some()).count();
        if live <= keep_max {
            return Vec::new();
        }
        let current = self.current;
        let mut freed = Vec::new();
        for (i, slot) in self.arenas.iter_mut().enumerate().rev() {
            if live <= keep_max {
                break;
            }
            if Some(i) != current
                && slot
                    .as_ref()
                    .is_some_and(|a| a.waiting == 0 && a.sent_in.saturating_add(idle_subs) <= finished)
                && let Some(a) = slot.take()
            {
                freed.push(a.buffer);
                live -= 1;
            }
        }
        freed
    }

    /// A piece cut from arena `arena` (a [`Piece`]'s) is taken by
    /// submission `number`: the arena is used again once that one has
    /// finished. Nothing for a buffer of its own.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        self.taken_many(arena, 1, number);
    }

    /// `count` pieces cut from arena `arena` (e.g. coalesced into one queued
    /// copy) are taken by submission `number`: decrements `waiting` by `count`
    /// so the arena returns to the free pool once `number` finishes.
    pub(crate) fn taken_many(&mut self, arena: Option<usize>, count: u32, number: u64) {
        if let Some(i) = arena
            && let Some(a) = self.arenas.get_mut(i).and_then(Option::as_mut)
        {
            a.waiting = a.waiting.saturating_sub(count);
            a.sent_in = a.sent_in.max(number);
        }
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = if self.own { self.len } else { ARENA };
        let (buffer, data) = host.upload_buffer(crate::hostmem::Pool::Upload, bytes)?;
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
}
