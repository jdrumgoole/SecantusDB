//! `std::sort` as Microsoft's C++ library (MSVC STL) implements it
//! (`<algorithm>`: `_Sort_unchecked`, `_Partition_by_median_guess_unchecked`,
//! `_Guess_median_unchecked`, `_Med3_unchecked`, `_Insertion_sort_unchecked`),
//! step for step. MSVC STL is the library of the Windows build, whose mongod
//! is the reference there (RM-10036): mongod 8.2.11 for Windows leaves
//! documents whose sort keys tie exactly where this algorithm does.
//!
//! Transcribed from MSVC 14.44.35207 (Visual Studio 2022). The introsort
//! sorts ranges of up to 32 by insertion, which is stable; a larger range
//! takes the median of three (Tukey's ninther above 40) as its pivot and
//! partitions three ways, the elements equal to the pivot gathered around
//! it, and after 1.5 log2(n) divisions falls back on a heap sort. Its heap
//! algorithms are libstdc++'s step for step (`_Pop_heap_hole_by_index`
//! descends to the larger child, the left one only when the right is less,
//! then rises as `_Push_heap_by_index` does; `_Make_heap_unchecked` starts
//! at the same parent), so they are [`super::make_heap`] and
//! [`super::sort_heap`].
//!
//! `less(a, b)` is the comparator the C++ code passes: a strict weak order.
//! A C++ move is a clone here, and every comparison reads the same values
//! the C++ reads, so the two leave the same order.

/// `_ISORT_MAX`: the largest range sorted by insertion.
const ISORT_MAX: usize = 32;

/// `_Insertion_sort_unchecked` over `v[first..last]`.
fn insertion_sort<T: Clone, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    first: usize,
    last: usize,
    less: &F,
) {
    if first == last {
        return;
    }
    let mut mid = first;
    loop {
        mid += 1;
        if mid == last {
            return;
        }
        let mut hole = mid;
        let val = v[mid].clone();
        if less(&val, &v[first]) {
            // A new earliest element: everything before it moves up one.
            for i in (first..mid).rev() {
                v[i + 1] = v[i].clone();
            }
            v[first] = val;
        } else {
            let mut prev = hole;
            loop {
                prev -= 1;
                if !less(&val, &v[prev]) {
                    break;
                }
                v[hole] = v[prev].clone();
                hole = prev;
            }
            v[hole] = val;
        }
    }
}

/// `_Med3_unchecked`: the median of the three to `mid`.
fn med3<T, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, mid: usize, last: usize, less: &F) {
    if less(&v[mid], &v[first]) {
        v.swap(mid, first);
    }
    if less(&v[last], &v[mid]) {
        v.swap(last, mid);
        if less(&v[mid], &v[first]) {
            v.swap(mid, first);
        }
    }
}

/// `_Guess_median_unchecked`: `last` is inclusive.
fn guess_median<T, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    first: usize,
    mid: usize,
    last: usize,
    less: &F,
) {
    let count = last - first;
    if 40 < count {
        // Tukey's ninther.
        let step = (count + 1) >> 3;
        let two_step = step << 1;
        med3(v, first, first + step, first + two_step, less);
        med3(v, mid - step, mid, mid + step, less);
        med3(v, last - two_step, last - step, last, less);
        med3(v, first + step, mid, last - step, less);
    } else {
        med3(v, first, mid, last, less);
    }
}

/// `_Partition_by_median_guess_unchecked` over `v[first..last]`: the range
/// of the elements equal to the pivot, `(pfirst, plast)`.
fn partition<T, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    first: usize,
    last: usize,
    less: &F,
) -> (usize, usize) {
    let mid = first + ((last - first) >> 1);
    guess_median(v, first, mid, last - 1, less);
    let mut pfirst = mid;
    let mut plast = pfirst + 1;

    while first < pfirst && !less(&v[pfirst - 1], &v[pfirst]) && !less(&v[pfirst], &v[pfirst - 1]) {
        pfirst -= 1;
    }
    while plast < last && !less(&v[plast], &v[pfirst]) && !less(&v[pfirst], &v[plast]) {
        plast += 1;
    }

    let mut gfirst = plast;
    let mut glast = pfirst;

    loop {
        while gfirst < last {
            if less(&v[pfirst], &v[gfirst]) {
                // Greater: stays where it is.
            } else if less(&v[gfirst], &v[pfirst]) {
                break;
            } else if plast != gfirst {
                v.swap(plast, gfirst);
                plast += 1;
            } else {
                plast += 1;
            }
            gfirst += 1;
        }

        while first < glast {
            let glast_prev = glast - 1;
            if less(&v[glast_prev], &v[pfirst]) {
                // Less: stays where it is.
            } else if less(&v[pfirst], &v[glast_prev]) {
                break;
            } else {
                pfirst -= 1;
                if pfirst != glast_prev {
                    v.swap(pfirst, glast_prev);
                }
            }
            glast -= 1;
        }

        if glast == first && gfirst == last {
            return (pfirst, plast);
        }

        if glast == first {
            // No room at the bottom: the pivot rotates upward.
            if plast != gfirst {
                v.swap(pfirst, plast);
            }
            plast += 1;
            v.swap(pfirst, gfirst);
            pfirst += 1;
            gfirst += 1;
        } else if gfirst == last {
            // No room at the top: the pivot rotates downward.
            glast -= 1;
            pfirst -= 1;
            if glast != pfirst {
                v.swap(glast, pfirst);
            }
            plast -= 1;
            v.swap(pfirst, plast);
        } else {
            glast -= 1;
            v.swap(gfirst, glast);
            gfirst += 1;
        }
    }
}

/// `_Sort_unchecked` over `v[first..last]`, with `ideal` divisions left.
fn sort_unchecked<T: Clone, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    mut first: usize,
    mut last: usize,
    mut ideal: isize,
    less: &F,
) {
    loop {
        if last - first <= ISORT_MAX {
            insertion_sort(v, first, last, less);
            return;
        }
        if ideal <= 0 {
            super::make_heap(&mut v[first..last], less);
            super::sort_heap(&mut v[first..last], less);
            return;
        }
        let (mid_first, mid_second) = partition(v, first, last, less);
        // Allow 1.5 log2(n) divisions.
        ideal = (ideal >> 1) + (ideal >> 2);
        if mid_first - first < last - mid_second {
            sort_unchecked(v, first, mid_first, ideal, less);
            first = mid_second;
        } else {
            sort_unchecked(v, mid_second, last, ideal, less);
            last = mid_first;
        }
    }
}

/// `std::sort(v.begin(), v.end(), less)`.
pub fn sort<T: Clone, F: Fn(&T, &T) -> bool>(v: &mut [T], less: &F) {
    let n = v.len();
    sort_unchecked(v, 0, n, n as isize, less);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each item's key and its position in the order it came: the order
    /// ties are left in is what the algorithm decides.
    fn sorted(keys: &[i32]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..keys.len()).collect();
        sort(&mut order, &|a: &usize, b: &usize| keys[*a] < keys[*b]);
        order
    }

    #[test]
    fn it_sorts() {
        for n in [0, 1, 2, 31, 32, 33, 41, 100, 1000] {
            let keys: Vec<i32> = (0..n).map(|i| ((i * 7919) % 97) as i32).collect();
            let order = sorted(&keys);
            assert!(order.windows(2).all(|w| keys[w[0]] <= keys[w[1]]), "n={n}");
            let mut seen = order.clone();
            seen.sort_unstable();
            assert_eq!(seen, (0..n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_short_range_keeps_ties_in_the_order_they_came() {
        // Insertion sort up to 32: stable. mongod 8.2.11 for Windows, 20
        // documents `{_id: i, k: (7 i) % 3}` sorted by `k`.
        let keys: Vec<i32> = (0..20).map(|i| (i * 7) % 3).collect();
        assert_eq!(
            sorted(&keys),
            [0, 3, 6, 9, 12, 15, 18, 1, 4, 7, 10, 13, 16, 19, 2, 5, 8, 11, 14, 17]
        );
    }

    #[test]
    fn ties_come_where_mongod_for_windows_leaves_them() {
        // mongod 8.2.11 for Windows (Windows 11 build 26300, 2026-12-15):
        // the first 25 `_id`s of `find().sort({k: 1})` over n documents
        // `{_id: i, k: (7 i) % 3}`.
        let first25 = |n: i32| {
            let keys: Vec<i32> = (0..n).map(|i| (i * 7) % 3).collect();
            sorted(&keys).into_iter().take(25).collect::<Vec<usize>>()
        };
        assert_eq!(
            first25(40),
            [
                0, 27, 15, 3, 30, 33, 6, 18, 36, 9, 39, 21, 12, 24, 1, 4, 7, 10, 13, 16, 19, 28,
                22, 31, 25
            ]
        );
        assert_eq!(
            first25(100),
            [
                0, 66, 69, 3, 36, 72, 6, 75, 39, 9, 78, 81, 12, 42, 84, 15, 90, 45, 18, 93, 96, 21,
                48, 99, 24
            ]
        );
        assert_eq!(
            first25(300),
            [
                0, 144, 297, 3, 198, 294, 6, 102, 291, 9, 168, 288, 12, 195, 285, 15, 105, 282, 18,
                135, 279, 21, 192, 276, 24
            ]
        );
    }
}
