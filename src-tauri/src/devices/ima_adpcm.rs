//! Independent 320-sample P8AU/1 IMA ADPCM blocks.
pub(super) const BLOCK: usize = 164;
const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const INDEX_DELTA: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

pub(super) fn decode(block: &[u8]) -> Option<[i16; 320]> {
    if block.len() != BLOCK || block[2] > 88 || block[3] != 0 || block[BLOCK - 1] & 0xf0 != 0 {
        return None;
    }
    let mut predictor = i16::from_le_bytes([block[0], block[1]]) as i32;
    let mut index = i32::from(block[2]);
    let mut samples = [0; 320];
    samples[0] = predictor as i16;
    for (i, sample) in samples[1..].iter_mut().enumerate() {
        let code = (block[4 + i / 2] >> (4 * (i % 2))) & 0xf;
        let step = STEPS[index as usize];
        let delta = (step >> 3)
            + i32::from(code & 4 != 0) * step
            + i32::from(code & 2 != 0) * (step >> 1)
            + i32::from(code & 1 != 0) * (step >> 2);
        predictor = (predictor + if code & 8 != 0 { -delta } else { delta }).clamp(-32768, 32767);
        index = (index + INDEX_DELTA[(code & 7) as usize]).clamp(0, 88);
        *sample = predictor as i16;
    }
    Some(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::wire::unhex;

    #[test]
    fn shared_reference_vectors_and_independent_reordered_blocks() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/p8au-adpcm.json")).unwrap();
        let vectors = fixture["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 7);
        for index in [6, 0, 3, 5, 1, 4, 2, 6] {
            let v = &vectors[index];
            let block = unhex(v["block"].as_str().unwrap(), BLOCK).unwrap();
            let bytes = |field: &str| unhex(v[field].as_str().unwrap(), 640).unwrap();
            let as_samples = |data: &[u8]| {
                data.chunks_exact(2)
                    .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                    .collect::<Vec<_>>()
            };
            let got = decode(&block).unwrap();
            let input = as_samples(&bytes("input"));
            assert_eq!(
                got.as_slice(),
                as_samples(&bytes("decoded")),
                "{}",
                v["name"]
            );
            assert_eq!(got[0], input[0]);
            let errors: Vec<_> = got
                .iter()
                .zip(input)
                .map(|(&a, b)| (i64::from(a) - i64::from(b)).abs())
                .collect();
            assert_eq!(
                errors.iter().map(|err| (err * err) as u64).sum::<u64>(),
                v["squaredError"].as_u64().unwrap()
            );
            assert_eq!(
                *errors.iter().max().unwrap(),
                v["maxError"].as_i64().unwrap()
            );
            if index == 1 {
                assert!(got.iter().all(|&sample| sample == 0));
            }
            if index == 2 {
                assert_eq!(got[1], i16::MAX);
            }
            if index == 3 {
                assert_eq!(got[1], i16::MIN);
            }
        }
    }

    #[test]
    fn rejects_bad_length_index_reserved_and_pad() {
        for len in [0, 1, 3, BLOCK - 1, BLOCK + 1, 640] {
            assert!(decode(&vec![0; len]).is_none());
        }
        for (offset, value) in [(2, 89), (2, 255), (3, 1), (BLOCK - 1, 0xa0)] {
            let mut block = [0; BLOCK];
            block[offset] = value;
            assert!(decode(&block).is_none());
        }
    }
}
