//! The bytes of an index key, for the places that order, bound or print keys
//! without a storage index at hand (dbCheck, `explain`).

use bson::Bson;
use secantus_core::collation::Collation;
use secantus_core::engine_text::EngineText;
pub(crate) use secantus_core::index_key::Edge;
use secantus_core::index_key::{Directions, KeyError, KeyVersion, KeyWriter};

/// The key fields of `values` alone, each with whether its field is
/// descending: a prefix of every key that begins with them.
pub(crate) fn prefix(
    values: &[(&Bson, bool)],
    collation: Option<&Collation>,
) -> Result<Vec<u8>, KeyError> {
    Ok(written(values, collation)?.fields().to_vec())
}

/// The key of `values` with the end byte that puts it at `edge`: that of an
/// entry, or before or after every entry with these values.
pub(crate) fn key(
    values: &[(&Bson, bool)],
    edge: Edge,
    collation: Option<&Collation>,
) -> Result<Vec<u8>, KeyError> {
    Ok(written(values, collation)?.finish(edge).0)
}

fn written(values: &[(&Bson, bool)], collation: Option<&Collation>) -> Result<KeyWriter, KeyError> {
    let directions: Vec<i32> = values
        .iter()
        .map(|(_, descending)| if *descending { -1 } else { 1 })
        .collect();
    let mut writer = KeyWriter::new(KeyVersion::Two, Directions::new(&directions));
    let text = EngineText::collated(collation);
    for (v, _) in values {
        writer.field(v, &text)?;
    }
    Ok(writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use md5::{Digest, Md5};

    fn entry(values: &[(&Bson, bool)]) -> Vec<u8> {
        key(values, Edge::Exact, None).unwrap()
    }

    /// The digests a dbCheck of mongod 8.2.11 gave for one-key batches,
    /// 2026-11-14.
    #[test]
    fn matches_mongod_digests() {
        let cases: &[(Bson, &str)] = &[
            (Bson::Int32(1), "b5c54e4624123e81d712a68d99825698"),
            (Bson::Null, "984ea8b06596c0c007d9f86d797bd776"),
            (
                Bson::String("ab".into()),
                "e60c7d0f872e988cc09acd60a33ed2df",
            ),
            (Bson::Double(1.5), "ab1f8fd94c2a8138db664d4c1e43f7ac"),
            (Bson::Double(f64::NAN), "d58e078a948eed7070cb33950025c968"),
            (
                Bson::Double(f64::NEG_INFINITY),
                "0519d64453eedc73d0899c850008108a",
            ),
            (Bson::Int64(i64::MIN), "8df5bb3401f16e920e9d930a49d8ac8a"),
            (Bson::Double(-2.25), "210a2d1b1dfb7e6e7efbf553e0f393d2"),
            (Bson::Double(-0.0), "9f2d45ee695def07af5eb95de82561ce"),
            (Bson::Double(1e-300), "9c8d5ab80fe0276ad6dd5b9d14b7abba"),
            (Bson::Double(0.1), "71a00cf6e0ca37cc90f309313841cda0"),
            (Bson::Double(123456.789), "a5a73b84af4fdcbb8abc0b0eccde4ce8"),
            (
                Bson::Double(2f64.powi(60)),
                "e78a1c83d08db21e2091604a7f8bd63c",
            ),
            (Bson::Double(1e300), "4a4d9050b915e3ebdb0f0541b3d8d25e"),
            (
                Bson::Double(f64::INFINITY),
                "65550c111b004e96d0f3220aa4260045",
            ),
        ];
        for (v, want) in cases {
            let digest = Md5::digest(entry(&[(v, false)]));
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, *want, "{v:?}");
        }
    }

    /// A decimal a double holds exactly shares the double's bytes (RM-838).
    #[test]
    fn decimal_equal_to_a_double() {
        let d = |s: &str| Bson::Decimal128(s.parse().unwrap());
        for (dv, n) in [
            (d("4"), Bson::Int32(4)),
            (d("1.50"), Bson::Double(1.5)),
            (d("-2.25"), Bson::Double(-2.25)),
            (d("-0"), Bson::Int32(0)),
            (d("NaN"), Bson::Double(f64::NAN)),
            (d("-Infinity"), Bson::Double(f64::NEG_INFINITY)),
            (d("1180591620717411303424"), Bson::Double(2f64.powi(70))),
        ] {
            assert_eq!(entry(&[(&dv, false)]), entry(&[(&n, false)]), "{dv:?}");
        }
    }

    #[test]
    fn compound_and_descending() {
        let (one, a) = (Bson::Int32(1), Bson::String("a".into()));
        assert_eq!(
            entry(&[(&one, false), (&a, false)]),
            [43, 2, 60, b'a', 0, 4]
        );
        assert_eq!(entry(&[(&one, true)]), [!43, !2, 4]);
        assert_eq!(
            entry(&[(&Bson::Document(doc! {"a": 1}), false)]),
            [70, 30, b'a', 0, 43, 2, 0, 4]
        );
        assert_eq!(prefix(&[(&one, false)], None).unwrap(), [43, 2]);
        assert_eq!(
            key(&[(&one, false)], Edge::Before, None).unwrap(),
            [43, 2, 1]
        );
        assert_eq!(
            key(&[(&one, false)], Edge::After, None).unwrap(),
            [43, 2, 254]
        );
    }
}
