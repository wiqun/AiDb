use super::*;

#[test]
fn roundtrip_empty_multi_block_and_trailer_padding() {
    let mut buf = Vec::new();
    let mut writer = LogFrameWriter::new(&mut buf);

    let near_end = vec![0xAB; LOG_BLOCK_SIZE - LOG_HEADER_SIZE - 4];
    let large = vec![0xCD; LOG_BLOCK_SIZE * 2 + 500];
    writer.add_record(b"").unwrap();
    writer.add_record(&near_end).unwrap();
    writer.add_record(b"after-pad").unwrap();
    writer.add_record(&large).unwrap();

    let mut reader = LogFrameReader::new(buf.as_slice());
    assert_eq!(
        reader.read_record().unwrap(),
        ReadFrameOutcome::Record(vec![])
    );
    assert_eq!(
        reader.read_record().unwrap(),
        ReadFrameOutcome::Record(near_end)
    );
    assert_eq!(
        reader.read_record().unwrap(),
        ReadFrameOutcome::Record(b"after-pad".to_vec())
    );
    assert_eq!(
        reader.read_record().unwrap(),
        ReadFrameOutcome::Record(large)
    );
    assert_eq!(reader.read_record().unwrap(), ReadFrameOutcome::Eof);
}

#[test]
fn truncated_tail_and_preallocated_zero_tail() {
    let mut buf = Vec::new();
    let mut writer = LogFrameWriter::new(&mut buf);
    writer.add_record(b"first-valid").unwrap();
    let valid_end = writer.total_bytes_written();
    writer
        .add_record(&vec![0x11; LOG_BLOCK_SIZE + 100])
        .unwrap();

    let partial = &buf[..LOG_BLOCK_SIZE];
    let mut r1 = LogFrameReader::new(partial);
    assert_eq!(
        r1.read_record().unwrap(),
        ReadFrameOutcome::Record(b"first-valid".to_vec())
    );
    assert_eq!(
        r1.read_record().unwrap(),
        ReadFrameOutcome::TruncatedTail {
            valid_offset: valid_end
        }
    );

    let mut zero_tailed = buf[..valid_end as usize].to_vec();
    zero_tailed.extend_from_slice(&vec![0u8; 4096]);
    let mut r2 = LogFrameReader::new(zero_tailed.as_slice());
    assert_eq!(
        r2.read_record().unwrap(),
        ReadFrameOutcome::Record(b"first-valid".to_vec())
    );
    assert_eq!(
        r2.read_record().unwrap(),
        ReadFrameOutcome::TruncatedTail {
            valid_offset: valid_end
        }
    );
}

#[test]
fn mid_file_corruption_and_bad_fragment_order_rejected() {
    let mut buf = Vec::new();
    let mut writer = LogFrameWriter::new(&mut buf);
    writer.add_record(b"record-1").unwrap();
    writer.add_record(b"record-2").unwrap();

    let mut flipped = buf.clone();
    flipped[LOG_HEADER_SIZE] ^= 0x01;
    let mut r1 = LogFrameReader::new(flipped.as_slice());
    assert!(matches!(r1.read_record(), Err(Error::Corruption(_))));

    let mut bad_order = Vec::new();
    let payload = b"orphan";
    let crc = mask_crc(crc32c::crc32c_append(
        crc32c(&[RecordType::Middle as u8]),
        payload,
    ));
    bad_order.extend_from_slice(&crc.to_le_bytes());
    bad_order.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    bad_order.push(RecordType::Middle as u8);
    bad_order.extend_from_slice(payload);

    let mut r2 = LogFrameReader::new(bad_order.as_slice());
    assert!(matches!(r2.read_record(), Err(Error::Corruption(_))));
}

#[test]
fn add_record_in_place_matches_add_record_byte_for_byte() {
    let payloads = [
        vec![],
        b"short-wal-batch".to_vec(),
        vec![0x5A; LOG_BLOCK_SIZE - LOG_HEADER_SIZE - 16],
        b"cross-block-boundary-payload".to_vec(),
        vec![0x7E; LOG_BLOCK_SIZE * 2 + 123],
    ];

    let mut expected_buf = Vec::new();
    let mut expected_writer = LogFrameWriter::new(&mut expected_buf);
    for p in &payloads {
        expected_writer.add_record(p).expect("add_record");
    }

    let mut actual_buf = Vec::new();
    let mut actual_writer = LogFrameWriter::new(&mut actual_buf);
    for p in &payloads {
        let mut framed = vec![0u8; LOG_HEADER_SIZE + p.len()];
        framed[LOG_HEADER_SIZE..].copy_from_slice(p);
        actual_writer
            .add_record_in_place(&mut framed)
            .expect("add_record_in_place");
    }

    assert_eq!(actual_buf, expected_buf);
    let mut reader = LogFrameReader::new(actual_buf.as_slice());
    for p in &payloads {
        assert_eq!(
            reader.read_record().expect("read"),
            ReadFrameOutcome::Record(p.clone())
        );
    }
    assert_eq!(reader.read_record().expect("eof"), ReadFrameOutcome::Eof);
}

#[test]
fn add_record_across_32k_boundary_issues_single_write_and_roundtrips() {
    struct CountingSink {
        buf: Vec<u8>,
        writes: usize,
    }
    impl LogSink for CountingSink {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.writes += 1;
            self.buf.extend_from_slice(data);
            Ok(())
        }
    }

    let sink = CountingSink {
        buf: vec![0u8; LOG_BLOCK_SIZE - 5],
        writes: 0,
    };
    let mut writer = LogFrameWriter::with_offset(sink, (LOG_BLOCK_SIZE - 5) as u64);
    writer.add_record(b"after-zero-pad").expect("zero pad");
    assert_eq!(writer.inner().writes, 1);

    let sink2 = CountingSink {
        buf: vec![0u8; LOG_BLOCK_SIZE - 100],
        writes: 0,
    };
    let mut writer2 = LogFrameWriter::with_offset(sink2, (LOG_BLOCK_SIZE - 100) as u64);
    let cross_payload = vec![0xA5u8; 300];
    writer2.add_record(&cross_payload).expect("first+last");
    assert_eq!(writer2.inner().writes, 1);

    let big_payload = vec![0x3Cu8; LOG_BLOCK_SIZE * 2 + 500];
    writer2.add_record(&big_payload).expect("first+middle+last");
    assert_eq!(writer2.inner().writes, 2);

    let mut full_buf = Vec::new();
    let mut fw = LogFrameWriter::new(&mut full_buf);
    let filler = vec![0x11u8; LOG_BLOCK_SIZE - 100 - LOG_HEADER_SIZE];
    fw.add_record(&filler).expect("filler");
    let cs = CountingSink {
        buf: full_buf,
        writes: 0,
    };
    let mut fw2 = LogFrameWriter::with_offset(cs, (LOG_BLOCK_SIZE - 100) as u64);
    fw2.add_record(&cross_payload).expect("cross");
    fw2.add_record(&big_payload).expect("big");
    assert_eq!(fw2.inner().writes, 2);

    let cs_done = fw2.into_inner();
    let mut rd = LogFrameReader::new(cs_done.buf.as_slice());
    assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Record(filler));
    assert_eq!(
        rd.read_record().unwrap(),
        ReadFrameOutcome::Record(cross_payload)
    );
    assert_eq!(
        rd.read_record().unwrap(),
        ReadFrameOutcome::Record(big_payload)
    );
    assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Eof);
}

#[test]
fn add_record_slices_matches_add_record_and_uses_single_vectored_call() {
    struct VectoredCountingSink {
        buf: Vec<u8>,
        vectored_calls: usize,
        single_calls: usize,
    }
    impl LogSink for VectoredCountingSink {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.single_calls += 1;
            self.buf.extend_from_slice(data);
            Ok(())
        }
        fn write_all_vectored(&mut self, bufs: &[std::io::IoSlice<'_>]) -> Result<()> {
            self.vectored_calls += 1;
            for b in bufs {
                self.buf.extend_from_slice(b);
            }
            Ok(())
        }
    }

    let mut expected = Vec::new();
    let mut w_exp = LogFrameWriter::new(&mut expected);

    let sink = VectoredCountingSink {
        buf: Vec::new(),
        vectored_calls: 0,
        single_calls: 0,
    };
    let mut w_act = LogFrameWriter::new(sink);

    let cases: Vec<Vec<Vec<u8>>> = vec![
        vec![],
        vec![b"hdr".to_vec(), b"short".to_vec()],
        vec![b"hdr".to_vec(), vec![0x12; 20_000]],
        vec![
            b"h".to_vec(),
            vec![0x34; LOG_BLOCK_SIZE - 6000],
            vec![0x56; 1000],
        ],
        vec![vec![0x78; LOG_BLOCK_SIZE * 2 + 123], b"tail".to_vec()],
    ];

    for parts in &cases {
        let combined: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        w_exp.add_record(&combined).expect("exp");
        w_act.add_record_slices(&refs).expect("act");
    }

    let inner = w_act.into_inner();
    assert_eq!(inner.buf, expected);
    assert!(inner.vectored_calls >= 3);
    assert!(inner.single_calls >= 1);

    let mut rd = LogFrameReader::new(inner.buf.as_slice());
    for parts in &cases {
        let combined: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        assert_eq!(
            rd.read_record().unwrap(),
            ReadFrameOutcome::Record(combined)
        );
    }
    assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Eof);
}

#[test]
fn add_record_slices_coalesce_and_vectored_boundaries_roundtrip() {
    struct ShortChunkSink {
        buf: Vec<u8>,
        max_chunk: usize,
    }
    impl LogSink for ShortChunkSink {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            for chunk in data.chunks(self.max_chunk) {
                self.buf.extend_from_slice(chunk);
            }
            Ok(())
        }
        fn write_all_vectored(&mut self, bufs: &[std::io::IoSlice<'_>]) -> Result<()> {
            for b in bufs {
                self.write_all(b)?;
            }
            Ok(())
        }
    }

    let sizes = [100usize, 4096, 4212, 16_384, 16_385, 70_000];
    let payloads: Vec<Vec<u8>> = sizes
        .iter()
        .enumerate()
        .map(|(i, &sz)| vec![0x30 + i as u8; sz])
        .collect();

    let mut full_buf = Vec::new();
    let mut w_full = LogFrameWriter::new(&mut full_buf);
    let mut w_short = LogFrameWriter::new(ShortChunkSink {
        buf: Vec::new(),
        max_chunk: 13,
    });

    for p in &payloads {
        let split = p.len() / 3;
        let slices = [&p[..split], &p[split..]];
        w_full.add_record_slices(&slices).expect("full");
        w_short.add_record_slices(&slices).expect("short");
    }

    let short_buf = w_short.into_inner().buf;
    assert_eq!(full_buf, short_buf);

    let mut rd = LogFrameReader::new(full_buf.as_slice());
    for p in &payloads {
        assert_eq!(
            rd.read_record().unwrap(),
            ReadFrameOutcome::Record(p.clone())
        );
    }
    assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Eof);
}
