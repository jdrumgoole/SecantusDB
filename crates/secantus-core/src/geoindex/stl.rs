//! `push_heap` and `pop_heap` as libstdc++ and libc++ sift. The greatest
//! element, by `less`, is at the front.

/// Whether this build follows libc++ (macOS on arm64) rather than libstdc++.
pub const LIBCXX: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// Moves the element at `at` up while its parent is strictly less.
fn sift_up<T>(v: &mut [T], mut at: usize, less: &impl Fn(&T, &T) -> bool) {
    while at > 0 {
        let parent = (at - 1) / 2;
        if !less(&v[parent], &v[at]) {
            break;
        }
        v.swap(parent, at);
        at = parent;
    }
}

/// Moves the element at the front down to a leaf, always to the greater
/// child, and returns where it ends. `right` says which of two equal children.
fn sink<T>(v: &mut [T], right: bool, less: &impl Fn(&T, &T) -> bool) -> usize {
    let mut at = 0;
    loop {
        let left = 2 * at + 1;
        if left >= v.len() {
            return at;
        }
        let mut child = left;
        if left + 1 < v.len() {
            let take_right = if right {
                !less(&v[left + 1], &v[left])
            } else {
                less(&v[left], &v[left + 1])
            };
            child += usize::from(take_right);
        }
        v.swap(at, child);
        at = child;
    }
}

/// The last element joins the heap made by the others.
pub fn push_heap<T>(v: &mut [T], less: &impl Fn(&T, &T) -> bool) {
    if !v.is_empty() {
        sift_up(v, v.len() - 1, less);
    }
}

/// The greatest element goes to the end; the others stay a heap. libstdc++:
/// the hole sinks to a leaf, to the right child of two equal ones, then the
/// former last element fills it and moves up.
pub fn pop_heap<T>(v: &mut [T], less: &impl Fn(&T, &T) -> bool) {
    let n = v.len();
    if n > 1 {
        v.swap(0, n - 1);
        let at = sink(&mut v[..n - 1], true, less);
        sift_up(&mut v[..n - 1], at, less);
    }
}

/// The same for libc++: the hole sinks through the whole array, to the left
/// child of two equal ones, before the last element fills it.
pub fn libcxx_pop_heap<T>(v: &mut [T], less: &impl Fn(&T, &T) -> bool) {
    let n = v.len();
    if n > 1 {
        let at = sink(v, false, less);
        if at != n - 1 {
            v.swap(at, n - 1);
            sift_up(&mut v[..n - 1], at, less);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pops(n: u32, pop: impl Fn(&mut [(u32, u32)])) -> Vec<u32> {
        let mut v = Vec::new();
        for i in 0..n {
            v.push((0, i));
            push_heap(&mut v, &|a, b| a.0 < b.0);
        }
        let mut out = Vec::new();
        while !v.is_empty() {
            pop(&mut v);
            out.extend(v.pop().map(|e| e.1));
        }
        out
    }

    #[test]
    fn equal_elements_leave_as_each_library_sifts() {
        let gnu = |v: &mut [(u32, u32)]| pop_heap(v, &|a, b| a.0 < b.0);
        assert_eq!(pops(5, gnu), [0, 2, 4, 1, 3]);
        assert_eq!(pops(10, gnu), [0, 2, 6, 9, 8, 5, 7, 4, 1, 3]);
        let llvm = |v: &mut [(u32, u32)]| libcxx_pop_heap(v, &|a, b| a.0 < b.0);
        assert_eq!(pops(4, llvm), [0, 1, 3, 2]);
    }
}
