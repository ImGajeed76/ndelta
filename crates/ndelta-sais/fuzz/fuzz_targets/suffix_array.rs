//! `suffix_array` gives divsufsort's answer. The first input byte, if below 8, folds the rest
//! onto that many symbols (small alphabets recurse deeply).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&fold, rest)) = data.split_first() else {
        return;
    };
    let text: Vec<u8> = if fold > 0 && fold < 8 { rest.iter().map(|b| b % fold).collect() } else { rest.to_vec() };
    let mut expected = vec![0i32; text.len()];
    divsufsort::sort_in_place(&text, &mut expected);
    let ours: Vec<i32> = ndelta_sais::suffix_array(&text).into_iter().map(|p| i32::try_from(p).unwrap_or(-1)).collect();
    assert_eq!(ours, expected);
});
