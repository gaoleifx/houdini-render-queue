//! 「自然序」字符串比较：把连续数字当成数值，而不是逐字节的字典序。
//!
//! 节点路径里常带序号（`cache_0`、`cache_1`、…`cache_11`），按普通字符串比较会得到
//! `0, 1, 10, 2` 这种顺序——人看着就是乱的。这里把数字段取出来按大小比、
//! 其余段按不区分大小写的字节比，得到 `0, 1, 2, 10, 11`。

use std::cmp::Ordering;

/// 去掉数字段的前导零（`007` → `7`），全零则留一个 `0`
fn trim_zeros(d: &[u8]) -> &[u8] {
    let mut i = 0;
    while i + 1 < d.len() && d[i] == b'0' {
        i += 1;
    }
    &d[i..]
}

/// 自然序比较两个字符串。相等时返回 `Ordering::Equal`（调用方负责稳定序）。
pub fn cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        let (ca, cb) = (ab[i], bb[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let si = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let na = trim_zeros(&ab[si..i]);
            let nb = trim_zeros(&bb[sj..j]);
            // 位数多的数值大；位数相同再逐字节比
            let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if o != Ordering::Equal {
                return o;
            }
            // 数值相同（`7` vs `07`）：前导零少的排前面，让顺序可预测
            let o2 = (i - si).cmp(&(j - sj));
            if o2 != Ordering::Equal {
                return o2;
            }
        } else if ca == cb {
            i += 1;
            j += 1;
        } else {
            // 先按小写比（`Cache` 与 `cache` 视为同一档），再按原字节定先后
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            return if la != lb { la.cmp(&lb) } else { ca.cmp(&cb) };
        }
    }
    (ab.len() - i).cmp(&(bb.len() - j))
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    fn sorted(v: &[&str]) -> Vec<String> {
        let mut w: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        w.sort_by(|a, b| cmp(a, b));
        w
    }

    #[test]
    fn numbers_sort_by_value() {
        assert_eq!(
            sorted(&["/out/cache_10", "/out/cache_2", "/out/cache_0", "/out/cache_1"]),
            vec![
                "/out/cache_0",
                "/out/cache_1",
                "/out/cache_2",
                "/out/cache_10"
            ]
        );
    }

    #[test]
    fn zero_to_eleven() {
        let mut v: Vec<String> = (0..12).map(|i| format!("/obj/geo1/filecache{i}")).collect();
        // 打乱成字典序，再跑自然序，应回到 0..11
        v.sort();
        v.sort_by(|a, b| cmp(a, b));
        let expect: Vec<String> = (0..12).map(|i| format!("/obj/geo1/filecache{i}")).collect();
        assert_eq!(v, expect);
    }

    #[test]
    fn multi_level_numbers() {
        assert_eq!(
            sorted(&["/out/r2_10", "/out/r2_2", "/out/r10_1", "/out/r1_3"]),
            vec!["/out/r1_3", "/out/r2_2", "/out/r2_10", "/out/r10_1"]
        );
    }

    #[test]
    fn plain_prefix_and_case() {
        assert_eq!(cmp("abc", "abd"), Ordering::Less);
        assert_eq!(cmp("Cache", "cache"), Ordering::Less);
        assert_eq!(cmp("cache", "cache"), Ordering::Equal);
        assert_eq!(cmp("cache", "cache2"), Ordering::Less);
        // 数值相同、前导零不同：零少的在前
        assert_eq!(cmp("n7", "n007"), Ordering::Less);
    }
}
