use axum::http::{HeaderMap, HeaderValue};
use slipstream_services::{
    archive_check::verify_zip_reader,
    geo::{Cdn, ConnectionHints, CountryRange, GeoDatabase, Location, RttTier},
};
use std::{
    io::{Cursor, Write},
    time::Duration,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

#[test]
fn geo_csv_binary_and_cidr_include_boundaries_and_keep_address_families_separate() {
    let csv =
        "2001:db8::10,2001:db8::20,JP\n203.0.113.20,203.0.113.40,US\n203.0.113.1,203.0.113.19,EG\n";
    let db = GeoDatabase::from_csv(csv.as_bytes()).unwrap();
    let mut binary = vec![];
    db.write_binary(&mut binary).unwrap();
    let round_trip = GeoDatabase::from_binary(binary.as_slice()).unwrap();
    for db in [db, round_trip] {
        for (address, expected) in [
            ("203.0.113.1", Some("EG")),
            ("203.0.113.19", Some("EG")),
            ("203.0.113.20", Some("US")),
            ("203.0.113.40", Some("US")),
            ("203.0.113.41", None),
            ("2001:db8::f", None),
            ("2001:db8::10", Some("JP")),
            ("2001:db8::20", Some("JP")),
            ("2001:db8::21", None),
            ("::ffff:203.0.113.20", Some("US")),
        ] {
            let actual = db.lookup(address.parse().unwrap());
            assert_eq!(actual.as_ref().map(|code| code.as_str()), expected);
        }
    }
    let range = CountryRange::cidr("198.51.100.0/26".parse().unwrap(), "CA".parse().unwrap());
    let ipv6 = CountryRange::cidr("2001:db8:abcd::/48".parse().unwrap(), "EG".parse().unwrap());
    let db = GeoDatabase::from_ranges([range.clone(), ipv6]).unwrap();
    assert_eq!(
        db.lookup("198.51.100.63".parse().unwrap()).unwrap().name(),
        Some("Canada")
    );
    assert!(db.lookup("198.51.100.64".parse().unwrap()).is_none());
    assert_eq!(
        db.lookup("2001:db8:abcd:ffff::1".parse().unwrap())
            .unwrap()
            .name(),
        Some("Egypt")
    );
    assert!(GeoDatabase::from_ranges([range.clone(), range]).is_err());
    assert!(GeoDatabase::from_binary(&binary[..binary.len() - 1]).is_err());
}

#[test]
fn geo_classifies_local_proxy_cdn_and_exact_rtt_thresholds() {
    let db = GeoDatabase::default();
    for address in [
        "127.0.0.2",
        "10.8.0.5",
        "172.16.0.1",
        "192.168.1.1",
        "::1",
        "fd00::12",
        "::ffff:127.0.0.1",
    ] {
        let hints = ConnectionHints {
            address: Some(address.parse().unwrap()),
            ..Default::default()
        };
        assert_eq!(db.describe(hints).location, Location::LocalNetwork);
    }
    let location = db.describe(ConnectionHints {
        address: Some("127.0.0.1".parse().unwrap()),
        through_proxy: true,
        ..Default::default()
    });
    assert_eq!(location.location, Location::ThroughProxy);
    assert_eq!(location.to_string(), "Through proxy");
    assert_eq!(db.describe(ConnectionHints::default()).to_string(), "");
    assert_eq!(
        db.describe(ConnectionHints {
            rtt: Some(Duration::from_millis(52)),
            ..Default::default()
        })
        .to_string(),
        "~52 ms (near)"
    );
    assert_eq!(
        db.describe(ConnectionHints {
            address: Some("128.103.1.2".parse().unwrap()),
            rtt: Some(Duration::from_millis(24)),
            ..Default::default()
        })
        .to_string(),
        "US · United States · ~24 ms (near)"
    );
    for (rtt, expected) in [
        (59, RttTier::Near),
        (60, RttTier::Medium),
        (150, RttTier::Medium),
        (151, RttTier::Far),
    ] {
        assert_eq!(RttTier::classify(Duration::from_millis(rtt)), expected);
    }
    for (address, expected) in [
        ("104.16.0.1", Cdn::Cloudflare),
        ("13.32.3.4", Cdn::CloudFront),
        ("151.101.0.1", Cdn::Fastly),
        ("23.32.0.1", Cdn::Akamai),
    ] {
        let result = db.describe(ConnectionHints {
            address: Some(address.parse().unwrap()),
            ..Default::default()
        });
        assert_eq!(result.cdn, Some(expected));
        assert_eq!(result.location, Location::Unknown);
        assert_eq!(result.to_string(), format!("{expected:?}"));
    }
    let mut headers = HeaderMap::new();
    headers.insert("x-amz-cf-pop", HeaderValue::from_static("test"));
    assert_eq!(
        db.describe(ConnectionHints {
            asn: Some(16509),
            headers: Some(&headers),
            ..Default::default()
        })
        .cdn,
        Some(Cdn::CloudFront)
    );
    assert_eq!(
        db.describe(ConnectionHints {
            asn: Some(20940),
            ..Default::default()
        })
        .cdn,
        Some(Cdn::Akamai)
    );
}

#[test]
fn zip_checks_clean_stored_and_deflated_entries_and_reports_exact_damaged_range() {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "stored.txt",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
    writer
        .write_all(b"deliberately corrupt this entry")
        .unwrap();
    writer
        .start_file(
            "deflated.txt",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
    writer.write_all(b"this is a clean deflated entry").unwrap();
    writer
        .add_directory("directory/", SimpleFileOptions::default())
        .unwrap();
    let mut bytes = writer.finish().unwrap().into_inner();
    let report = verify_zip_reader(Cursor::new(&bytes)).unwrap();
    assert_eq!(report.total_entries, 3);
    assert!(report.damaged_ranges.is_empty());

    let (head, data, end) = {
        let mut archive = ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let entry = archive.by_index_raw(0).unwrap();
        let start = entry.data_start().unwrap();
        (entry.header_start(), start, start + entry.compressed_size())
    };
    bytes[data as usize + 3] ^= 0x40;
    let report = verify_zip_reader(Cursor::new(bytes)).unwrap();
    assert_eq!(report.total_entries, 3);
    assert_eq!(report.damaged_ranges.len(), 1);
    assert_eq!(report.damaged_ranges[0], head..end);
}

#[test]
fn zip_range_includes_the_descriptor_of_a_corrupted_streamed_entry() {
    let mut bytes = Vec::new();
    let mut writer = ZipWriter::new_stream(&mut bytes);
    writer
        .start_file(
            "stream.txt",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
    writer.write_all(b"streamed data").unwrap();
    writer
        .start_file(
            "next.txt",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
    writer.write_all(b"next").unwrap();
    writer.finish().unwrap();

    assert!(verify_zip_reader(Cursor::new(&bytes))
        .unwrap()
        .damaged_ranges
        .is_empty());
    let (start, data, following_header) = {
        let mut archive = ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let entry = archive.by_index_raw(0).unwrap();
        assert!(entry.flags().is_using_data_descriptor());
        let (start, data) = (entry.header_start(), entry.data_start().unwrap());
        drop(entry);
        (
            start,
            data,
            archive.by_index_data(1).unwrap().header_start(),
        )
    };
    bytes[data as usize] ^= 1;
    let report = verify_zip_reader(Cursor::new(bytes)).unwrap();
    assert_eq!(report.damaged_ranges.len(), 1);
    assert_eq!(report.damaged_ranges[0], start..following_header);
}
