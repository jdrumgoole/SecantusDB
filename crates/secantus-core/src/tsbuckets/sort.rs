//! The order of the measurements of one series in a command: by time, equal times as `mongod` has them.

/// Runs up to this length are left to the insertion at the end.
const SHORT: usize = 16;

/// Sorts by `time`. Up to 16 items keep their order when times are equal. With more, equal times come
/// in the order that a quicksort with a pivot of three and a last insertion gives.
pub fn by_time<T>(items: Vec<T>, time: impl Fn(&T) -> i64) -> Vec<T> {
    let mut keys: Vec<(i64, usize)> = items.iter().map(&time).zip(0..).collect();
    if keys.windows(2).all(|pair| pair[0].0 < pair[1].0) {
        return items;
    }
    if keys.len() > SHORT {
        // This many levels are enough for any but hostile input.
        let levels = 2 * keys.len().ilog2();
        split(&mut keys, levels);
    }
    // An insertion of each item after those not greater is a stable sort.
    keys.sort_by_key(|key| key.0);
    let mut items: Vec<Option<T>> = items.into_iter().map(Some).collect();
    keys.iter().filter_map(|&(_, i)| items[i].take()).collect()
}

/// Splits until the parts are short: what is in one part is not greater than what is in the next.
fn split(mut keys: &mut [(i64, usize)], mut levels: u32) {
    while keys.len() > SHORT && levels > 0 {
        levels -= 1;
        let cut = split_once(keys);
        let (low, high) = keys.split_at_mut(cut);
        split(high, levels);
        keys = low;
    }
}

/// Moves the pivot to the front, exchanges what is on the wrong side of it, and gives the place of the cut.
fn split_once(keys: &mut [(i64, usize)]) -> usize {
    let pivot = middle_of(keys, 1, keys.len() / 2, keys.len() - 1);
    keys.swap(0, pivot);
    let pivot = keys[0].0;
    let (mut low, mut high) = (1, keys.len());
    loop {
        // One of the three is not less than the pivot and one not greater, so both searches end.
        while keys[low].0 < pivot {
            low += 1;
        }
        high -= 1;
        while pivot < keys[high].0 {
            high -= 1;
        }
        if low >= high {
            return low;
        }
        keys.swap(low, high);
        low += 1;
    }
}

/// Which of the three places holds the middle key.
fn middle_of(keys: &[(i64, usize)], a: usize, b: usize, c: usize) -> usize {
    let less = |x: usize, y: usize| keys[x].0 < keys[y].0;
    if less(a, b) {
        if less(b, c) {
            b
        } else if less(a, c) {
            c
        } else {
            a
        }
    } else if less(a, c) {
        a
    } else if less(b, c) {
        c
    } else {
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hundred_equal_times() {
        let sorted = by_time((0..100).collect(), |_| 0);
        assert_eq!(sorted[..3], [62, 74, 73]);
        let mut all = sorted.clone();
        all.sort_unstable();
        assert_eq!(all, (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn sixteen_keep_their_order() {
        let items: Vec<(i64, usize)> = (0..16).map(|i| ((i % 3) as i64, i)).collect();
        let mut expected = items.clone();
        expected.sort();
        assert_eq!(by_time(items, |item| item.0), expected);
    }

    #[test]
    fn any_input_comes_out_in_order() {
        let mut seed = 7u64;
        for n in [17, 18, 33, 500, 5000] {
            for most in [1, 2, 10, 1 << 40] {
                let mut next = || {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    ((seed >> 20) % most) as i64
                };
                let mut items: Vec<(i64, usize)> = (0..n).map(|i| (next(), i)).collect();
                if most == 10 {
                    items.sort();
                    items.reverse();
                }
                let sorted = by_time(items, |item| item.0);
                assert!(sorted.windows(2).all(|pair| pair[0].0 <= pair[1].0));
                assert_eq!(sorted.len(), n);
            }
        }
    }
}
