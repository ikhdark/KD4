use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::ptr::{slice_from_raw_parts_mut, NonNull};

use crate::chars::Char;

const MAX_MATRIX_SIZE: usize = 100 * 1024; // 100*1024 = 100KB

// these two aren't hard maxima, instead we simply allow whatever will fit into memory
const MAX_HAYSTACK_LEN: usize = 2048; // 64KB
const MAX_NEEDLE_LEN: usize = 2048; // 64KB

struct MatrixLayout<C: Char> {
    haystack_len: usize,
    needle_len: usize,
    row_width: usize,
    matrix_cells: usize,
    layout: Layout,
    haystack_off: usize,
    bonus_off: usize,
    rows_off: usize,
    score_off: usize,
    matrix_off: usize,
    _phantom: PhantomData<C>,
}
impl<C: Char> MatrixLayout<C> {
    fn new(haystack_len: usize, needle_len: usize) -> Option<Self> {
        let row_width = haystack_len.checked_sub(needle_len)?.checked_add(1)?;
        let matrix_cells = row_width.checked_mul(needle_len)?;
        let haystack_layout = Layout::array::<C>(haystack_len).ok()?;
        let bonus_layout = Layout::array::<u8>(haystack_len).ok()?;
        let rows_layout = Layout::array::<u16>(needle_len).ok()?;
        let score_layout = Layout::array::<ScoreCell>(row_width).ok()?;
        let matrix_layout = Layout::array::<MatrixCell>(matrix_cells).ok()?;

        let haystack_off = 0;
        let (layout, bonus_off) = haystack_layout.extend(bonus_layout).ok()?;
        let (layout, rows_off) = layout.extend(rows_layout).ok()?;
        let (layout, score_off) = layout.extend(score_layout).ok()?;
        let (layout, matrix_off) = layout.extend(matrix_layout).ok()?;
        Some(MatrixLayout {
            haystack_len,
            needle_len,
            row_width,
            matrix_cells,
            layout,
            haystack_off,
            bonus_off,
            rows_off,
            score_off,
            matrix_off,
            _phantom: PhantomData,
        })
    }

    fn fits_slab(&self) -> bool {
        let capacity = size_of::<MatcherData>();
        self.layout.align() <= align_of::<MatcherData>()
            && self.layout.size() <= capacity
            && self
                .matrix_cells
                .checked_mul(size_of::<MatrixCell>())
                .and_then(|bytes| self.matrix_off.checked_add(bytes))
                .is_some_and(|end| end <= capacity)
    }

    /// # Safety
    ///
    /// `ptr` must point to a slab allocated with `Layout::new::<MatcherData>()`,
    /// and `self.fits_slab()` must have returned true.
    #[allow(clippy::type_complexity)]
    unsafe fn fields_from_ptr(
        &self,
        ptr: NonNull<u8>,
    ) -> (
        *mut [C],
        *mut [u8],
        *mut [u16],
        *mut [ScoreCell],
        *mut [MatrixCell],
    ) {
        let base = ptr.as_ptr();
        let haystack = base.add(self.haystack_off) as *mut C;
        let haystack = slice_from_raw_parts_mut(haystack, self.haystack_len);
        let bonus = base.add(self.bonus_off);
        let bonus = slice_from_raw_parts_mut(bonus, self.haystack_len);
        let rows = base.add(self.rows_off) as *mut u16;
        let rows = slice_from_raw_parts_mut(rows, self.needle_len);
        let cells = base.add(self.score_off) as *mut ScoreCell;
        let cells = slice_from_raw_parts_mut(cells, self.row_width);
        let matrix = base.add(self.matrix_off) as *mut MatrixCell;
        let matrix = slice_from_raw_parts_mut(matrix, self.matrix_cells);
        (haystack, bonus, rows, cells, matrix)
    }
}

const _SIZE_CHECK: () = {
    if size_of::<ScoreCell>() != 8 {
        panic!()
    }
};

// Reusing the slab for a different path can put these cells over previous
// haystack bytes, or vice versa. Keep the eight-byte layout padding-free and
// valid for every bit pattern; a bool could be invalid before the first write.
#[repr(C, align(8))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScoreCell {
    pub score: u16,
    pub consecutive_bonus: u16,
    pub matched: u32,
}

pub(crate) struct MatcherDataView<'a, C: Char> {
    pub haystack: &'a mut [C],
    // stored as a separate array instead of struct
    // to avoid padding since char is too large and u8 too small :/
    pub bonus: &'a mut [u8],
    pub current_row: &'a mut [ScoreCell],
    pub row_offs: &'a mut [u16],
    pub matrix_cells: &'a mut [MatrixCell],
}
#[repr(transparent)]
pub struct MatrixCell(pub(crate) u8);

impl MatrixCell {
    pub fn set(&mut self, p_match: bool, m_match: bool) {
        self.0 = p_match as u8 | ((m_match as u8) << 1);
    }

    pub fn get(&self, m_matrix: bool) -> bool {
        let mask = m_matrix as u8 + 1;
        (self.0 & mask) != 0
    }
}

// we only use this to construct the layout for the slab allocation
#[allow(unused)]
struct MatcherData {
    haystack: [char; MAX_HAYSTACK_LEN],
    bonus: [u8; MAX_HAYSTACK_LEN],
    row_offs: [u16; MAX_NEEDLE_LEN],
    scratch_space: [ScoreCell; MAX_HAYSTACK_LEN],
    matrix: [u8; MAX_MATRIX_SIZE],
}

pub(crate) struct MatrixSlab(NonNull<u8>);
unsafe impl Sync for MatrixSlab {}
unsafe impl Send for MatrixSlab {}
impl UnwindSafe for MatrixSlab {}
impl RefUnwindSafe for MatrixSlab {}

impl MatrixSlab {
    pub fn new() -> Self {
        let layout = Layout::new::<MatcherData>();
        // safety: the matrix is never zero sized (hardcoded constants)
        let ptr = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(ptr) else {
            handle_alloc_error(layout)
        };
        MatrixSlab(ptr.cast())
    }

    pub(crate) fn alloc<C: Char>(
        &mut self,
        haystack_: &[C],
        needle_len: usize,
    ) -> Option<MatcherDataView<'_, C>> {
        // Keep the existing work budget, distinct from the packed cell count.
        if haystack_.len() > u16::MAX as usize
            // Keeps the optimal matcher's u16 DP scores within range.
            || needle_len > MAX_NEEDLE_LEN
            || haystack_.len().checked_mul(needle_len)? > MAX_MATRIX_SIZE
        {
            return None;
        }
        let matrix_layout = MatrixLayout::<C>::new(haystack_.len(), needle_len)?;
        if !matrix_layout.fits_slab() {
            return None;
        }
        // The slab's allocation has sufficient alignment and space for the
        // disjoint fields returned by Layout::extend.
        unsafe {
            let (haystack, bonus, rows, current_row, matrix_cells) =
                matrix_layout.fields_from_ptr(self.0);
            // copy haystack before creating references to ensure we don't create
            // references to invalid chars (which may or may not be UB)
            haystack_
                .as_ptr()
                .copy_to_nonoverlapping(haystack as *mut _, haystack_.len());
            Some(MatcherDataView {
                haystack: &mut *haystack,
                row_offs: &mut *rows,
                bonus: &mut *bonus,
                current_row: &mut *current_row,
                matrix_cells: &mut *matrix_cells,
            })
        }
    }
}

impl Drop for MatrixSlab {
    fn drop(&mut self) {
        unsafe { dealloc(self.0.as_ptr(), Layout::new::<MatcherData>()) };
    }
}
