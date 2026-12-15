//! The C++ standard library's heap and sort algorithms, step for step as
//! libstdc++ implements them (`stl_heap.h`, `stl_algo.h`).
//!
//! mongod's slot-based engine keeps `$topN`, `$bottomN`, `$maxN` and `$minN`
//! in a heap built with `std::push_heap` / `std::pop_heap` and sorts the
//! result with `std::sort`, none of which is stable. Which of several values
//! that compare equal survive, and in what order, is whatever these
//! algorithms do with them. libstdc++ is the library of the Linux build,
//! which is mongod's exemplar (RM-280).
//!
//! mongod's external sorter sorts what it holds with `std::sort` too
//! (`NoLimitSorter::sort`), so the order of documents whose sort keys
//! compare equal is the library's there as well (RM-402). The macOS build
//! links libc++, whose `std::sort` is [`libcxx::sort`] (RM-526), and the
//! Windows build MSVC's, whose `std::sort` is [`msvc::sort`] (RM-10036).
//!
//! `less(a, b)` is the comparator the C++ code passes: a strict weak order.
//!
//! The heap steps move elements with swaps where libstdc++ moves them into
//! a hole: the hole always holds the value being placed, and every
//! comparison reads it from there, so the two orders are the same.

pub(crate) mod libcxx;
pub(crate) mod msvc;

/// `std::__push_heap`: the value at `hole` rises past each parent less
/// than it, no higher than `top`.
fn push_up<T, F: Fn(&T, &T) -> bool>(v: &mut [T], mut hole: usize, top: usize, less: &F) {
    while hole > top {
        let parent = (hole - 1) / 2;
        if !less(&v[parent], &v[hole]) {
            break;
        }
        v.swap(hole, parent);
        hole = parent;
    }
}

/// `std::__adjust_heap`: the value at `hole` goes down to a leaf, each
/// step to the greater child (the left one when they are equal), then
/// rises as `push_heap` would.
fn adjust<T, F: Fn(&T, &T) -> bool>(v: &mut [T], mut hole: usize, len: usize, less: &F) {
    let top = hole;
    let mut second = hole;
    while len >= 2 && second < (len - 1) / 2 {
        second = 2 * (second + 1);
        if less(&v[second], &v[second - 1]) {
            second -= 1;
        }
        v.swap(hole, second);
        hole = second;
    }
    if len >= 2 && len.is_multiple_of(2) && second == (len - 2) / 2 {
        second = 2 * (second + 1);
        v.swap(hole, second - 1);
        hole = second - 1;
    }
    push_up(v, hole, top, less);
}

/// `std::push_heap(v.begin(), v.end(), less)`: the last element joins the
/// heap in front of it.
pub fn push_heap<T, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let Some(last) = v.len().checked_sub(1) else {
        return;
    };
    push_up(v, last, 0, less);
}

/// `std::__pop_heap(first, last, result)`: the root goes to `result`, and
/// the element that was there is sifted into `v[..last]`.
fn pop_into<T, F: Fn(&T, &T) -> bool>(v: &mut [T], last: usize, result: usize, less: &F) {
    v.swap(0, result);
    adjust(v, 0, last, less);
}

/// `std::pop_heap(v.begin(), v.end(), less)`: the root moves to the end.
pub fn pop_heap<T, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    if v.len() > 1 {
        let last = v.len() - 1;
        pop_into(v, last, last, less);
    }
}

/// libc++'s `std::pop_heap` (the macOS build's), which takes the hole to a
/// leaf first, so of two equal children it can hand back the other one
/// (RM-559). `std::__pop_heap`: `__floyd_sift_down` takes the root's hole
/// to a leaf, each step to the greater child (the left one when they are
/// equal); the last element fills the hole and `__sift_up` raises it. The
/// root rides down in the hole by swaps, so no element is cloned.
pub fn libcxx_pop_heap<T, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let len = v.len();
    if len < 2 {
        return;
    }
    let mut hole = 0;
    let mut child = 0;
    loop {
        child = 2 * child + 1;
        if child + 1 < len && less(&v[child], &v[child + 1]) {
            child += 1;
        }
        v.swap(hole, child);
        hole = child;
        if child > (len - 2) / 2 {
            break;
        }
    }
    let last = len - 1;
    if hole != last {
        v.swap(hole, last);
        // `__sift_up` over the `hole + 1` elements before the filled hole.
        push_up(&mut v[..last], hole, 0, less);
    }
}

/// `std::make_heap(v.begin(), v.end(), less)`.
pub fn make_heap<T, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let len = v.len();
    if len < 2 {
        return;
    }
    let mut parent = (len - 2) / 2;
    loop {
        adjust(v, parent, len, less);
        if parent == 0 {
            return;
        }
        parent -= 1;
    }
}

/// `std::sort_heap(v.begin(), v.end(), less)`: each root in turn moves to
/// the end of what is left of the heap.
pub fn sort_heap<T, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let mut last = v.len();
    while last > 1 {
        last -= 1;
        pop_into(v, last, last, less);
    }
}

/// The build's own heap algorithms over positions: libc++'s on the macOS
/// arm64 build, libstdc++'s elsewhere ([`LIBCXX`]). mongod's `TopKSorter`
/// keeps its first `k` documents with them (RM-860).
pub mod build_heap {
    /// `std::make_heap`.
    pub fn make<F: Fn(&usize, &usize) -> bool>(v: &mut [usize], less: &F) {
        if super::LIBCXX {
            super::libcxx::make_heap(v, less);
        } else {
            super::make_heap(v, less);
        }
    }

    /// `std::push_heap`: the two libraries raise the last element alike.
    pub fn push<F: Fn(&usize, &usize) -> bool>(v: &mut [usize], less: &F) {
        super::push_heap(v, less);
    }

    /// `std::pop_heap`.
    pub fn pop<F: Fn(&usize, &usize) -> bool>(v: &mut [usize], less: &F) {
        if super::LIBCXX {
            super::libcxx_pop_heap(v, less);
        } else {
            super::pop_heap(v, less);
        }
    }

    /// `std::sort_heap`.
    pub fn sort<F: Fn(&usize, &usize) -> bool>(v: &mut [usize], less: &F) {
        if super::LIBCXX {
            super::libcxx::sort_heap(v, less);
        } else {
            super::sort_heap(v, less);
        }
    }
}

const THRESHOLD: usize = 16;

/// Whether the mongod build this server stands in for is macOS arm64's,
/// whose C++ library is libc++ rather than libstdc++: each platform's
/// mongod is the reference (Joe, 2026-11-07).
pub(crate) const LIBCXX: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// Whether the mongod build this server stands in for is Windows', whose
/// C++ library is Microsoft's (MSVC STL). Its heap algorithms are
/// libstdc++'s; its `std::sort` is its own ([`msvc::sort`], RM-10036).
pub(crate) const MSVC: bool = cfg!(target_env = "msvc");

fn median_to_first<T, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    result: usize,
    a: usize,
    b: usize,
    c: usize,
    less: &F,
) {
    let pick = if less(&v[a], &v[b]) {
        if less(&v[b], &v[c]) {
            b
        } else if less(&v[a], &v[c]) {
            c
        } else {
            a
        }
    } else if less(&v[a], &v[c]) {
        a
    } else if less(&v[b], &v[c]) {
        c
    } else {
        b
    };
    v.swap(result, pick);
}

fn partition<T, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    mut first: usize,
    mut last: usize,
    pivot: usize,
    less: &F,
) -> usize {
    loop {
        while less(&v[first], &v[pivot]) {
            first += 1;
        }
        last -= 1;
        while less(&v[pivot], &v[last]) {
            last -= 1;
        }
        if first >= last {
            return first;
        }
        v.swap(first, last);
        first += 1;
    }
}

fn introsort_loop<T: Clone, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    first: usize,
    mut last: usize,
    mut depth: u32,
    less: &F,
) {
    while last - first > THRESHOLD {
        if depth == 0 {
            // `std::__partial_sort(first, last, last)`: a heap sort.
            let part = &mut v[first..last];
            make_heap(part, less);
            let mut end = part.len();
            while end > 1 {
                end -= 1;
                pop_into(part, end, end, less);
            }
            return;
        }
        depth -= 1;
        let mid = first + (last - first) / 2;
        median_to_first(v, first, first + 1, mid, last - 1, less);
        let cut = partition(v, first + 1, last, first, less);
        introsort_loop(v, cut, last, depth, less);
        last = cut;
    }
}

fn linear_insert<T: Clone, F: Fn(&T, &T) -> bool>(v: &mut [T], mut last: usize, less: &F) {
    let value = v[last].clone();
    let mut next = last - 1;
    while less(&value, &v[next]) {
        v[last] = v[next].clone();
        last = next;
        next -= 1;
    }
    v[last] = value;
}

fn insertion_sort<T: Clone, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    first: usize,
    last: usize,
    less: &F,
) {
    if first == last {
        return;
    }
    for i in first + 1..last {
        if less(&v[i], &v[first]) {
            let value = v[i].clone();
            for j in (first..i).rev() {
                v[j + 1] = v[j].clone();
            }
            v[first] = value;
        } else {
            linear_insert(v, i, less);
        }
    }
}

/// `std::sort` as the build's C++ library runs it: libc++'s on the macOS
/// arm64 build ([`libcxx::sort`], RM-526), MSVC STL's on the Windows build
/// ([`msvc::sort`], RM-10036), libstdc++'s ([`sort`]) everywhere else.
pub fn build_sort<T: Clone, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    if LIBCXX {
        libcxx::sort(v, less);
    } else if MSVC {
        msvc::sort(v, less);
    } else {
        sort(v, less);
    }
}

/// `std::sort` as the Windows build's MSVC STL runs it there
/// ([`msvc::sort`], RM-10036), libstdc++'s ([`sort`]) everywhere else.
/// For the call sites the macOS build's libc++ has not been measured at
/// (SBE's `$topN` / `$bottomN` / `$maxN` / `$minN`, whose heap steps are
/// libstdc++'s too).
pub fn sort_unless_libcxx<T: Clone, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    if MSVC {
        msvc::sort(v, less);
    } else {
        sort(v, less);
    }
}

/// `std::sort(v.begin(), v.end(), less)`.
pub fn sort<T: Clone, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let n = v.len();
    if n < 2 {
        return;
    }
    let depth = 2 * (usize::BITS - 1 - n.leading_zeros());
    introsort_loop(v, 0, n, depth, less);
    if n > THRESHOLD {
        insertion_sort(v, 0, THRESHOLD, less);
        for i in THRESHOLD..n {
            linear_insert(v, i, less);
        }
    } else {
        insertion_sort(v, 0, n, less);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_like_a_sort() {
        let mut v: Vec<i32> = (0..200).map(|i| (i * 7919) % 101).collect();
        sort(&mut v, &|a, b| a < b);
        assert!(v.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn heap_keeps_its_root() {
        let mut v: Vec<i32> = Vec::new();
        for x in [5, 3, 9, 1, 7, 9, 2] {
            v.push(x);
            push_heap(&mut v, &|a, b| a < b);
        }
        assert_eq!(v[0], 9);
        pop_heap(&mut v, &|a, b| a < b);
        assert_eq!(v.last(), Some(&9));
        assert_eq!(v[0], 9);
    }

    /// Past the insertion-sort threshold, introsort moves equal elements:
    /// 200 positions over ten keys (RM-312's gap test) put the twenty of
    /// the least key in libstdc++'s order. The model reproduces g++ 15.2's
    /// order for the 40 documents of RM-402 (`sorter`'s test).
    #[test]
    fn introsort_leaves_equal_elements_where_libstdcxx_does() {
        let key = |i: usize| (i.is_multiple_of(2), i % 5);
        let mut v: Vec<usize> = (1..=200).collect();
        sort(&mut v, &|a, b| key(*a) < key(*b));
        assert_eq!(
            v[..20],
            [
                165, 25, 155, 55, 65, 145, 185, 75, 135, 15, 45, 85, 175, 125, 95, 195, 5, 115,
                105, 35
            ]
        );
    }

    /// Equal keys, told apart by a tag: libstdc++'s insertion sort keeps
    /// equal elements in place.
    #[test]
    fn short_sort_keeps_equal_elements_in_order() {
        let mut v = vec![(1, 'a'), (0, 'b'), (1, 'c'), (0, 'd')];
        sort(&mut v, &|a, b| a.0 < b.0);
        assert_eq!(v, vec![(0, 'b'), (0, 'd'), (1, 'a'), (1, 'c')]);
    }
}
