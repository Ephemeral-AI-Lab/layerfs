//! Exactness tests for the zero-dependency safe-Rust SWAR scanner in
//! `filesystem::text::bytes_scan`.
use layerfs_store_service::filesystem::text::bytes_scan::{
    ascii_no_nul, ascii_no_nul_lacks, count_byte, find_byte, rfind_byte, AnyFinder, Finder,
    FinderFold, OwnedFinder, OwnedFinderFold,
};

fn naive_find(needle: &[u8], haystack: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn borrow_free_count_byte_matches_naive() {
    assert_eq!(count_byte(b'\n', b"\n\x0b"), 1);
    assert_eq!(count_byte(b'\n', b"\n\x0b\x09\x0a\x0b\x0c\x0d\n"), 3);
    let mut buf = [0u8; 16];
    for needle in [0u8, 1, b'\n', 0x7f, 0x80, 0xfe, 0xff] {
        for a in 0u8..=255 {
            for b in [
                0u8,
                a.wrapping_sub(1),
                a,
                a.wrapping_add(1),
                0x7f,
                0x80,
                0xff,
            ] {
                buf.fill(a ^ 0x55);
                buf[0] = a;
                buf[1] = b;
                let expected = buf.iter().filter(|&&x| x == needle).count();
                assert_eq!(
                    count_byte(needle, &buf),
                    expected,
                    "needle={needle:#x} a={a:#x} b={b:#x}"
                );
            }
        }
    }
}

#[test]
fn find_and_rfind_match_naive_across_alignments() {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state & 0xff) as u8
    };
    let buf: Vec<u8> = (0..137).map(|_| next()).collect();
    for start in 0..16 {
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 63, 64, 65, buf.len() - start] {
            if start + len > buf.len() {
                continue;
            }
            let slice = &buf[start..start + len];
            for needle in [
                0u8,
                1,
                b'\n',
                0x7f,
                0x80,
                0xff,
                slice.first().copied().unwrap_or(0),
            ] {
                assert_eq!(
                    find_byte(needle, slice),
                    slice.iter().position(|&b| b == needle)
                );
                assert_eq!(
                    rfind_byte(needle, slice),
                    slice.iter().rposition(|&b| b == needle)
                );
                assert_eq!(
                    count_byte(needle, slice),
                    slice.iter().filter(|&&b| b == needle).count()
                );
            }
        }
    }
}

#[test]
fn finder_matches_naive_across_lengths_and_alignments() {
    let mut state: u64 = 0xd1b5_4a32_d192_ed03;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state & 0x03) as u8
    };
    let buf: Vec<u8> = (0..128).map(|_| next()).collect();
    for align in 0..16 {
        let hay = &buf[align..];
        for needle_len in 1..=32 {
            let mut needle: Vec<u8> = (0..needle_len).map(|i| (i & 3) as u8).collect();
            let finder = Finder::new(&needle);
            assert_eq!(finder.find(hay), naive_find(&needle, hay));
            if hay.len() >= needle_len {
                needle.copy_from_slice(&hay[hay.len() - needle_len..]);
                let finder = Finder::new(&needle);
                assert_eq!(finder.find(hay), naive_find(&needle, hay));
            }
        }
    }
    let hay = b"xx\n\x0b\n\x0bneedle\x01\x00xyz";
    assert_eq!(Finder::new(b"needle").find(hay), Some(6));
    assert_eq!(Finder::new(b"xyz").find(hay), Some(14));
    assert_eq!(Finder::new(b"needlf").find(hay), None);
}

fn naive_find_fold(needle: &[u8], haystack: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

#[test]
fn ascii_no_nul_and_lacks_cover_boundaries_and_non_ascii() {
    for len in 0..=33 {
        let base = vec![b'a'; len];
        assert!(ascii_no_nul(&base, false).is_ok());
        assert!(ascii_no_nul(&base, true).is_ok());
        for bad in [0u8, b'\r', 0x80, 0xff] {
            for pos in 0..len {
                let mut buf = base.clone();
                buf[pos] = bad;
                let res_keep_cr = ascii_no_nul(&buf, false);
                let res_drop_cr = ascii_no_nul(&buf, true);
                if bad == b'\r' {
                    assert!(res_keep_cr.is_ok(), "len={len} pos={pos}");
                    let at = res_drop_cr.expect_err("expected CR rejection");
                    assert!(at <= pos && pos - at < 8, "len={len} pos={pos} at={at}");
                } else {
                    let at1 = res_keep_cr.expect_err("expected bad byte rejection");
                    let at2 = res_drop_cr.expect_err("expected bad byte rejection");
                    assert!(
                        at1 <= pos && pos - at1 < 8,
                        "bad={bad:#x} pos={pos} at={at1}"
                    );
                    assert_eq!(at1, at2);
                }
            }
        }
    }

    let needles: &[&[u8]] = &[
        b"z",
        b"zz",
        b"aaa",
        b"ab",
        b"Needle",
        b"01234567",
        b"abcdefghijklm",
        b"abcdefghijklmnopq",
    ];
    let mut state: u64 = 0x243f_6a88_85a3_08d3;
    let mut next_ascii = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        b'a' + (state % 6) as u8
    };
    let clean: Vec<u8> = (0..48).map(|_| next_ascii()).collect();
    for &needle in needles {
        let finder = Finder::new(needle);
        for start in 0..12 {
            for len in [0, 1, 2, 7, 8, 9, 15, 16, 24, 33] {
                if start + len > clean.len() {
                    continue;
                }
                let hay = &clean[start..start + len];
                let expected = naive_find(needle, hay).is_none();
                assert_eq!(
                    ascii_no_nul_lacks(hay, &finder),
                    expected,
                    "needle={needle:?} start={start} len={len}"
                );
                if len > 0 {
                    for bad in [0u8, 0x80, 0xff] {
                        let mut dirty = hay.to_vec();
                        dirty[0] = bad;
                        assert!(!ascii_no_nul_lacks(&dirty, &finder));
                        dirty[0] = b'a';
                        dirty[len - 1] = bad;
                        assert!(!ascii_no_nul_lacks(&dirty, &finder));
                        if len > 2 {
                            dirty[len - 1] = b'a';
                            dirty[len / 2] = bad;
                            assert!(!ascii_no_nul_lacks(&dirty, &finder));
                        }
                    }
                }
            }
        }
    }

    // Worst-case repetitive input exercising the comparison-budget fallback:
    // returning `false` conservatively is valid; returning `true` must never lie.
    let rep_ab = b"ab".repeat(160);
    let rep_ab_finder = Finder::new(b"ababababababaaa");
    assert!(!ascii_no_nul_lacks(&rep_ab, &rep_ab_finder));
    assert!(naive_find(b"ababababababaaa", &rep_ab).is_none());
    let mut rep = vec![b'a'; 300];
    let rep_needle = b"aaaaaaaaaaaaaab";
    let rep_finder = Finder::new(rep_needle);
    assert!(ascii_no_nul_lacks(&rep, &rep_finder));
    rep.push(b'b');
    assert!(!ascii_no_nul_lacks(&rep, &rep_finder));
    assert!(ascii_no_nul_lacks(b"abc\rdef", &Finder::new(b"xyz")));
    assert!(!ascii_no_nul_lacks(b"abc\rdef", &Finder::new(b"\r")));
}

#[test]
fn finder_fold_owned_any_and_two_way_fallback_match_naive() {
    let mut state: u64 = 0x1319_8a2e_0370_7344;
    let mut next_byte = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        const ALPHABET: &[u8] = b"aAbBcC7_\x80\x81\xc0";
        ALPHABET[(state as usize) % ALPHABET.len()]
    };
    let buf: Vec<u8> = (0..120).map(|_| next_byte()).collect();
    let extra_needles: &[&[u8]] = &[
        b"a",
        b"Z",
        b"7",
        b"\x80",
        b"aaaa",
        b"AbCd",
        b"a\x80B",
        b"abaaba",
        b"abcde",
        b"\x80\x81\xc0",
    ];
    for start in 0..16 {
        let hay = &buf[start..];
        for &needle in extra_needles {
            let exact = Finder::new(needle);
            let owned_exact = OwnedFinder::new(needle.into());
            let fold = FinderFold::new(needle);
            let owned_fold = OwnedFinderFold::new(needle.into());
            let any_exact = AnyFinder::new(needle, false);
            let any_fold = AnyFinder::new(needle, true);
            let exp_exact = naive_find(needle, hay);
            let exp_fold = naive_find_fold(needle, hay);
            assert_eq!(exact.find(hay), exp_exact);
            assert_eq!(owned_exact.as_finder().find(hay), exp_exact);
            assert_eq!(any_exact.find(hay), exp_exact);
            assert_eq!(fold.find(hay), exp_fold);
            assert_eq!(owned_fold.as_finder().find(hay), exp_fold);
            assert_eq!(any_fold.find(hay), exp_fold);
        }
    }

    // Drive `compared > max_compared` into the Two-Way fallback for both
    // periodic and non-periodic needles under exact and ASCII-folded search.
    let mut periodic_hay = b"abab".repeat(90);
    periodic_hay.extend_from_slice(b"abaaba");
    let periodic_needle = b"aaaaaab";
    assert_eq!(
        Finder::new(periodic_needle).find(&periodic_hay),
        naive_find(periodic_needle, &periodic_hay)
    );
    let mut rep_exact = vec![b'a'; 300];
    rep_exact.extend_from_slice(b"aaaaab");
    let p_needle = b"aaaaaaaaaaab";
    assert_eq!(
        Finder::new(p_needle).find(&rep_exact),
        naive_find(p_needle, &rep_exact)
    );
    let mut rep_fold = vec![b'A'; 300];
    rep_fold.extend_from_slice(b"aAaAaB");
    let f_needle = b"aaAAaaAAaaAB";
    assert_eq!(
        FinderFold::new(f_needle).find(&rep_fold),
        naive_find_fold(f_needle, &rep_fold)
    );
    let non_periodic = b"aaaaaaaaaabc";
    let mut np_hay = vec![b'a'; 320];
    np_hay.extend_from_slice(b"aBc");
    assert_eq!(
        Finder::new(non_periodic).find(&np_hay),
        naive_find(non_periodic, &np_hay)
    );
    assert_eq!(
        FinderFold::new(non_periodic).find(&np_hay),
        naive_find_fold(non_periodic, &np_hay)
    );
    let periodic_match = b"abaaba";
    let mut pm_hay = b"aba".repeat(120);
    pm_hay.extend_from_slice(b"babaaba");
    assert_eq!(
        Finder::new(periodic_match).find(&pm_hay),
        naive_find(periodic_match, &pm_hay)
    );
    assert_eq!(
        FinderFold::new(b"AbAaBa").find(&pm_hay),
        naive_find_fold(b"AbAaBa", &pm_hay)
    );
    // Ensure non-ASCII bytes differing by 0x20 are never folded together.
    assert_eq!(FinderFold::new(b"\x80").find(b"\xa0"), None);
    assert_eq!(FinderFold::new(b"a\xc1").find(b"A\xe1"), None);
    assert_eq!(FinderFold::new(b"a\xc1").find(b"A\xc1"), Some(0));
}

#[test]
fn long_needles_nul_needle_and_fold_boundaries_match_naive() {
    for len in [255usize, 256, 257, 309] {
        let mut needle = vec![b'a'; len];
        needle[len - 1] = b'Z';
        let mut hay = vec![b'a'; len + 50];
        hay.extend_from_slice(&needle);
        assert_eq!(Finder::new(&needle).find(&hay), naive_find(&needle, &hay));
        let mut low = needle.clone();
        low[len - 1] = b'z';
        assert_eq!(
            FinderFold::new(&low).find(&hay),
            naive_find_fold(&low, &hay)
        );
        // Rarest byte at end (`Z`) still matches accurately when `a > b`.
        let mut miss = vec![b'a'; len + 200];
        assert!(ascii_no_nul_lacks(&miss, &Finder::new(&needle)));
        miss[len + 100] = b'Z';
        assert!(!ascii_no_nul_lacks(&miss, &Finder::new(&needle)));
    }
    // Needle containing NUL must make ascii_no_nul_lacks return false.
    let nul_needle = b"ab\0cd";
    assert!(!ascii_no_nul_lacks(b"ab\0cd", &Finder::new(nul_needle)));
    assert!(ascii_no_nul_lacks(b"abcdef", &Finder::new(nul_needle)));
    // FinderFold with non-ASCII bytes and comparison budget fallback (two_way_find).
    let mut fold_needle = vec![b'a'; 40];
    fold_needle.extend_from_slice(b"\xc1z");
    let mut fold_hay = vec![b'a'; 600];
    fold_hay.extend_from_slice(b"A\xe1Z");
    assert_eq!(FinderFold::new(&fold_needle).find(&fold_hay), None);
    fold_hay.extend_from_slice(&[b'a'; 40]);
    fold_hay.extend_from_slice(b"\xc1Z");
    assert_eq!(
        FinderFold::new(&fold_needle).find(&fold_hay),
        naive_find_fold(&fold_needle, &fold_hay)
    );
    // Punctuation adjacent to ASCII letter ranges must not fold into letters.
    for (p, q) in [(b'@', b'`'), (b'[', b'{')] {
        assert_eq!(FinderFold::new(&[p]).find(&[q]), None);
        assert_eq!(FinderFold::new(&[q]).find(&[p]), None);
    }
}
