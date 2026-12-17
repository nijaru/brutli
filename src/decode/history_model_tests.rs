use super::history::History;

fn next_u32(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

#[test]
fn short_copies_preserve_the_unwritten_suffix() {
    // Exercise a growing ring, an exact wrap and a wrap inside the source word.
    let mut state = 0x0123_4567;
    let bytes: Vec<_> = (0..1100).map(|_| next_u32(&mut state) as u8).collect();
    for retained in [120, 1024, 1031] {
        let mut history = History::new(10);
        history.push_slice(&bytes[..retained]);
        for start in [0, 7, 24] {
            let end = retained + start;
            for distance in 1..=48 {
                for count in 0..=17 {
                    for capacity in [7, 15, 16, 23] {
                        let mut output = [0xa5; 48];
                        output[..start].copy_from_slice(&bytes[retained..end]);
                        let mut expected = output;
                        let produced = count.min(capacity);
                        for i in 0..produced {
                            expected[start + i] = bytes[end - distance + i % distance];
                        }
                        assert_eq!(
                            history.copy_at(
                                &mut output[..start + capacity],
                                start,
                                distance,
                                count
                            ),
                            Ok(produced)
                        );
                        assert_eq!(
                            output, expected,
                            "retained={retained} start={start} distance={distance} count={count} capacity={capacity}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn bulk_history_matches_bytewise_reference_across_wraps() {
    let mut history = History::new(10);
    let mut model = Vec::new();
    let mut state = 0x6a09_e667_u32;

    for round in 0..256_usize {
        let literal_len = 1 + next_u32(&mut state) as usize % 1536;
        let mut literals = Vec::with_capacity(literal_len);
        for _ in 0..literal_len {
            literals.push(next_u32(&mut state) as u8);
        }

        // Split the literal run between retained history and the current
        // output. Matches can span both regions and then overlap themselves.
        let split = next_u32(&mut state) as usize % (literal_len + 1);
        history.commit(&literals[..split], false);
        let prefix = &literals[split..];
        model.extend_from_slice(&literals);

        let max_distance = history.distance_limit(prefix.len());
        assert_eq!(max_distance, model.len().min(1008));
        let distance = 1 + next_u32(&mut state) as usize % max_distance;
        let count = 1 + next_u32(&mut state) as usize % 2048;
        let output_len = 1 + next_u32(&mut state) as usize % 513;
        let produced = count.min(output_len);

        let mut expected = Vec::with_capacity(produced);
        for _ in 0..produced {
            let byte = model[model.len() - distance];
            expected.push(byte);
            model.push(byte);
        }

        let mut output = prefix.to_vec();
        output.resize(prefix.len() + output_len, 0);
        assert_eq!(
            history.copy_at(&mut output, prefix.len(), distance, count),
            Ok(produced),
            "round={round} distance={distance} count={count} output_len={output_len}"
        );
        assert_eq!(
            &output[prefix.len()..prefix.len() + produced],
            expected,
            "round={round} distance={distance} count={count} output_len={output_len}"
        );

        assert_eq!(&output[..prefix.len()], prefix);
        history.commit(&output[..prefix.len() + produced], false);
        let expected_previous = model[model.len() - 1];
        let expected_second_previous = model[model.len() - 2];
        assert_eq!(
            history.previous_bytes(),
            (expected_previous, expected_second_previous),
            "round={round}"
        );
    }
}
