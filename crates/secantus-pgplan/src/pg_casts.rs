//! PostgreSQL 15's built-in `pg_cast` rows (oids below 16384), measured from
//! the reference catalog. They answer the `pg_cast` relation (the server's
//! `casts.rs`) and decide which explicit casts exist at all: a cast between
//! two built-in types with no row here, and no I/O conversion (to or from a
//! string-category type), is PostgreSQL's 42846 `cannot cast type X to Y`.

/// PostgreSQL 15's built-in casts: `(oid, source, target, function oid,
/// context, method)`.
pub const BUILTIN_CASTS: &[(i64, i64, i64, i64, u8, u8)] = &[
    (10000, 20, 21, 714, b'a', b'f'),
    (10001, 20, 23, 480, b'a', b'f'),
    (10002, 20, 700, 652, b'i', b'f'),
    (10003, 20, 701, 482, b'i', b'f'),
    (10004, 20, 1700, 1781, b'i', b'f'),
    (10005, 21, 20, 754, b'i', b'f'),
    (10006, 21, 23, 313, b'i', b'f'),
    (10007, 21, 700, 236, b'i', b'f'),
    (10008, 21, 701, 235, b'i', b'f'),
    (10009, 21, 1700, 1782, b'i', b'f'),
    (10010, 23, 20, 481, b'i', b'f'),
    (10011, 23, 21, 314, b'a', b'f'),
    (10012, 23, 700, 318, b'i', b'f'),
    (10013, 23, 701, 316, b'i', b'f'),
    (10014, 23, 1700, 1740, b'i', b'f'),
    (10015, 700, 20, 653, b'a', b'f'),
    (10016, 700, 21, 238, b'a', b'f'),
    (10017, 700, 23, 319, b'a', b'f'),
    (10018, 700, 701, 311, b'i', b'f'),
    (10019, 700, 1700, 1742, b'a', b'f'),
    (10020, 701, 20, 483, b'a', b'f'),
    (10021, 701, 21, 237, b'a', b'f'),
    (10022, 701, 23, 317, b'a', b'f'),
    (10023, 701, 700, 312, b'a', b'f'),
    (10024, 701, 1700, 1743, b'a', b'f'),
    (10025, 1700, 20, 1779, b'a', b'f'),
    (10026, 1700, 21, 1783, b'a', b'f'),
    (10027, 1700, 23, 1744, b'a', b'f'),
    (10028, 1700, 700, 1745, b'i', b'f'),
    (10029, 1700, 701, 1746, b'i', b'f'),
    (10030, 790, 1700, 3823, b'a', b'f'),
    (10031, 1700, 790, 3824, b'a', b'f'),
    (10032, 23, 790, 3811, b'a', b'f'),
    (10033, 20, 790, 3812, b'a', b'f'),
    (10034, 23, 16, 2557, b'e', b'f'),
    (10035, 16, 23, 2558, b'e', b'f'),
    (10036, 5069, 28, 5071, b'e', b'f'),
    (10037, 20, 26, 1287, b'i', b'f'),
    (10038, 21, 26, 313, b'i', b'f'),
    (10039, 23, 26, 0, b'i', b'b'),
    (10040, 26, 20, 1288, b'a', b'f'),
    (10041, 26, 23, 0, b'a', b'b'),
    (10042, 26, 24, 0, b'i', b'b'),
    (10043, 24, 26, 0, b'i', b'b'),
    (10044, 20, 24, 1287, b'i', b'f'),
    (10045, 21, 24, 313, b'i', b'f'),
    (10046, 23, 24, 0, b'i', b'b'),
    (10047, 24, 20, 1288, b'a', b'f'),
    (10048, 24, 23, 0, b'a', b'b'),
    (10049, 24, 2202, 0, b'i', b'b'),
    (10050, 2202, 24, 0, b'i', b'b'),
    (10051, 26, 2202, 0, b'i', b'b'),
    (10052, 2202, 26, 0, b'i', b'b'),
    (10053, 20, 2202, 1287, b'i', b'f'),
    (10054, 21, 2202, 313, b'i', b'f'),
    (10055, 23, 2202, 0, b'i', b'b'),
    (10056, 2202, 20, 1288, b'a', b'f'),
    (10057, 2202, 23, 0, b'a', b'b'),
    (10058, 26, 2203, 0, b'i', b'b'),
    (10059, 2203, 26, 0, b'i', b'b'),
    (10060, 20, 2203, 1287, b'i', b'f'),
    (10061, 21, 2203, 313, b'i', b'f'),
    (10062, 23, 2203, 0, b'i', b'b'),
    (10063, 2203, 20, 1288, b'a', b'f'),
    (10064, 2203, 23, 0, b'a', b'b'),
    (10065, 2203, 2204, 0, b'i', b'b'),
    (10066, 2204, 2203, 0, b'i', b'b'),
    (10067, 26, 2204, 0, b'i', b'b'),
    (10068, 2204, 26, 0, b'i', b'b'),
    (10069, 20, 2204, 1287, b'i', b'f'),
    (10070, 21, 2204, 313, b'i', b'f'),
    (10071, 23, 2204, 0, b'i', b'b'),
    (10072, 2204, 20, 1288, b'a', b'f'),
    (10073, 2204, 23, 0, b'a', b'b'),
    (10074, 26, 2205, 0, b'i', b'b'),
    (10075, 2205, 26, 0, b'i', b'b'),
    (10076, 20, 2205, 1287, b'i', b'f'),
    (10077, 21, 2205, 313, b'i', b'f'),
    (10078, 23, 2205, 0, b'i', b'b'),
    (10079, 2205, 20, 1288, b'a', b'f'),
    (10080, 2205, 23, 0, b'a', b'b'),
    (10081, 26, 4191, 0, b'i', b'b'),
    (10082, 4191, 26, 0, b'i', b'b'),
    (10083, 20, 4191, 1287, b'i', b'f'),
    (10084, 21, 4191, 313, b'i', b'f'),
    (10085, 23, 4191, 0, b'i', b'b'),
    (10086, 4191, 20, 1288, b'a', b'f'),
    (10087, 4191, 23, 0, b'a', b'b'),
    (10088, 26, 2206, 0, b'i', b'b'),
    (10089, 2206, 26, 0, b'i', b'b'),
    (10090, 20, 2206, 1287, b'i', b'f'),
    (10091, 21, 2206, 313, b'i', b'f'),
    (10092, 23, 2206, 0, b'i', b'b'),
    (10093, 2206, 20, 1288, b'a', b'f'),
    (10094, 2206, 23, 0, b'a', b'b'),
    (10095, 26, 3734, 0, b'i', b'b'),
    (10096, 3734, 26, 0, b'i', b'b'),
    (10097, 20, 3734, 1287, b'i', b'f'),
    (10098, 21, 3734, 313, b'i', b'f'),
    (10099, 23, 3734, 0, b'i', b'b'),
    (10100, 3734, 20, 1288, b'a', b'f'),
    (10101, 3734, 23, 0, b'a', b'b'),
    (10102, 26, 3769, 0, b'i', b'b'),
    (10103, 3769, 26, 0, b'i', b'b'),
    (10104, 20, 3769, 1287, b'i', b'f'),
    (10105, 21, 3769, 313, b'i', b'f'),
    (10106, 23, 3769, 0, b'i', b'b'),
    (10107, 3769, 20, 1288, b'a', b'f'),
    (10108, 3769, 23, 0, b'a', b'b'),
    (10109, 25, 2205, 1079, b'i', b'f'),
    (10110, 1043, 2205, 1079, b'i', b'f'),
    (10111, 26, 4096, 0, b'i', b'b'),
    (10112, 4096, 26, 0, b'i', b'b'),
    (10113, 20, 4096, 1287, b'i', b'f'),
    (10114, 21, 4096, 313, b'i', b'f'),
    (10115, 23, 4096, 0, b'i', b'b'),
    (10116, 4096, 20, 1288, b'a', b'f'),
    (10117, 4096, 23, 0, b'a', b'b'),
    (10118, 26, 4089, 0, b'i', b'b'),
    (10119, 4089, 26, 0, b'i', b'b'),
    (10120, 20, 4089, 1287, b'i', b'f'),
    (10121, 21, 4089, 313, b'i', b'f'),
    (10122, 23, 4089, 0, b'i', b'b'),
    (10123, 4089, 20, 1288, b'a', b'f'),
    (10124, 4089, 23, 0, b'a', b'b'),
    (10125, 25, 1042, 0, b'i', b'b'),
    (10126, 25, 1043, 0, b'i', b'b'),
    (10127, 1042, 25, 401, b'i', b'f'),
    (10128, 1042, 1043, 401, b'i', b'f'),
    (10129, 1043, 25, 0, b'i', b'b'),
    (10130, 1043, 1042, 0, b'i', b'b'),
    (10131, 18, 25, 946, b'i', b'f'),
    (10132, 18, 1042, 860, b'a', b'f'),
    (10133, 18, 1043, 946, b'a', b'f'),
    (10134, 19, 25, 406, b'i', b'f'),
    (10135, 19, 1042, 408, b'a', b'f'),
    (10136, 19, 1043, 1401, b'a', b'f'),
    (10137, 25, 18, 944, b'a', b'f'),
    (10138, 1042, 18, 944, b'a', b'f'),
    (10139, 1043, 18, 944, b'a', b'f'),
    (10140, 25, 19, 407, b'i', b'f'),
    (10141, 1042, 19, 409, b'i', b'f'),
    (10142, 1043, 19, 1400, b'i', b'f'),
    (10143, 18, 23, 77, b'e', b'f'),
    (10144, 23, 18, 78, b'e', b'f'),
    (10145, 194, 25, 0, b'i', b'b'),
    (10146, 3361, 17, 0, b'i', b'b'),
    (10147, 3361, 25, 0, b'i', b'i'),
    (10148, 3402, 17, 0, b'i', b'b'),
    (10149, 3402, 25, 0, b'i', b'i'),
    (10150, 5017, 17, 0, b'i', b'b'),
    (10151, 5017, 25, 0, b'i', b'i'),
    (10152, 1082, 1114, 2024, b'i', b'f'),
    (10153, 1082, 1184, 1174, b'i', b'f'),
    (10154, 1083, 1186, 1370, b'i', b'f'),
    (10155, 1083, 1266, 2047, b'i', b'f'),
    (10156, 1114, 1082, 2029, b'a', b'f'),
    (10157, 1114, 1083, 1316, b'a', b'f'),
    (10158, 1114, 1184, 2028, b'i', b'f'),
    (10159, 1184, 1082, 1178, b'a', b'f'),
    (10160, 1184, 1083, 2019, b'a', b'f'),
    (10161, 1184, 1114, 2027, b'a', b'f'),
    (10162, 1184, 1266, 1388, b'a', b'f'),
    (10163, 1186, 1083, 1419, b'a', b'f'),
    (10164, 1266, 1083, 2046, b'a', b'f'),
    (10165, 600, 603, 4091, b'a', b'f'),
    (10166, 601, 600, 1532, b'e', b'f'),
    (10167, 602, 604, 1449, b'a', b'f'),
    (10168, 603, 600, 1534, b'e', b'f'),
    (10169, 603, 601, 1541, b'e', b'f'),
    (10170, 603, 604, 1448, b'a', b'f'),
    (10171, 603, 718, 1479, b'e', b'f'),
    (10172, 604, 600, 1540, b'e', b'f'),
    (10173, 604, 602, 1447, b'a', b'f'),
    (10174, 604, 603, 1446, b'e', b'f'),
    (10175, 604, 718, 1474, b'e', b'f'),
    (10176, 718, 600, 1416, b'e', b'f'),
    (10177, 718, 603, 1480, b'e', b'f'),
    (10178, 718, 604, 1544, b'e', b'f'),
    (10179, 829, 774, 4123, b'i', b'f'),
    (10180, 774, 829, 4124, b'i', b'f'),
    (10181, 650, 869, 0, b'i', b'b'),
    (10182, 869, 650, 1715, b'a', b'f'),
    (10183, 1560, 1562, 0, b'i', b'b'),
    (10184, 1562, 1560, 0, b'i', b'b'),
    (10185, 20, 1560, 2075, b'e', b'f'),
    (10186, 23, 1560, 1683, b'e', b'f'),
    (10187, 1560, 20, 2076, b'e', b'f'),
    (10188, 1560, 23, 1684, b'e', b'f'),
    (10189, 650, 25, 730, b'a', b'f'),
    (10190, 869, 25, 730, b'a', b'f'),
    (10191, 16, 25, 2971, b'a', b'f'),
    (10192, 142, 25, 0, b'a', b'b'),
    (10193, 25, 142, 2896, b'e', b'f'),
    (10194, 650, 1043, 730, b'a', b'f'),
    (10195, 869, 1043, 730, b'a', b'f'),
    (10196, 16, 1043, 2971, b'a', b'f'),
    (10197, 142, 1043, 0, b'a', b'b'),
    (10198, 1043, 142, 2896, b'e', b'f'),
    (10199, 650, 1042, 730, b'a', b'f'),
    (10200, 869, 1042, 730, b'a', b'f'),
    (10201, 16, 1042, 2971, b'a', b'f'),
    (10202, 142, 1042, 0, b'a', b'b'),
    (10203, 1042, 142, 2896, b'e', b'f'),
    (10204, 1042, 1042, 668, b'i', b'f'),
    (10205, 1043, 1043, 669, b'i', b'f'),
    (10206, 1083, 1083, 1968, b'i', b'f'),
    (10207, 1114, 1114, 1961, b'i', b'f'),
    (10208, 1184, 1184, 1967, b'i', b'f'),
    (10209, 1186, 1186, 1200, b'i', b'f'),
    (10210, 1266, 1266, 1969, b'i', b'f'),
    (10211, 1560, 1560, 1685, b'i', b'f'),
    (10212, 1562, 1562, 1687, b'i', b'f'),
    (10213, 1700, 1700, 1703, b'i', b'f'),
    (10214, 114, 3802, 0, b'a', b'i'),
    (10215, 3802, 114, 0, b'a', b'i'),
    (10216, 3802, 16, 3556, b'e', b'f'),
    (10217, 3802, 1700, 3449, b'e', b'f'),
    (10218, 3802, 21, 3450, b'e', b'f'),
    (10219, 3802, 23, 3451, b'e', b'f'),
    (10220, 3802, 20, 3452, b'e', b'f'),
    (10221, 3802, 700, 3453, b'e', b'f'),
    (10222, 3802, 701, 2580, b'e', b'f'),
    (10223, 3904, 4451, 4281, b'e', b'f'),
    (10224, 3926, 4536, 4296, b'e', b'f'),
    (10225, 3906, 4532, 4284, b'e', b'f'),
    (10226, 3912, 4535, 4293, b'e', b'f'),
    (10227, 3908, 4533, 4287, b'e', b'f'),
    (10228, 3910, 4534, 4290, b'e', b'f'),
];

/// Is there a built-in `pg_cast` row from `source` to `target` (any context)?
pub fn exists(source: i64, target: i64) -> bool {
    BUILTIN_CASTS
        .iter()
        .any(|(_, s, t, ..)| *s == source && *t == target)
}

/// `cost_qual_eval`'s charge, in `cpu_operator_cost` units, for an explicit
/// cast of a value of built-in type `source` to built-in type `target`, as
/// `find_coercion_pathway` builds it under COERCION_EXPLICIT: a `pg_cast`
/// row's function is a FuncExpr, its `procost` (1 for every built-in cast
/// function); a row with method `i`, or no row with either type of the
/// string category, is a CoerceViaIO, the source type's output function
/// and the target's input function (1 each). `None` for anything else --
/// the same type or a binary-coercible pair (a RelabelType, which
/// `examine_variable` strips and EXPLAIN does not print), user and
/// extension types, arrays, a user cast -- which a caller does not price.
pub fn explicit_cast_cost(source: i64, target: i64) -> Option<usize> {
    if source == target || source >= 16384 || target >= 16384 {
        return None;
    }
    let (sc, tc) = (
        crate::funcsig::category_of_oid(source)?,
        crate::funcsig::category_of_oid(target)?,
    );
    if matches!(sc, 'A' | 'P' | 'X') || matches!(tc, 'A' | 'P' | 'X') {
        return None;
    }
    let (Some(s), Some(t)) = (
        crate::pgtypes::name_of_oid(source),
        crate::pgtypes::name_of_oid(target),
    ) else {
        return None;
    };
    if crate::user_casts::find(s, t).is_some() {
        return None;
    }
    match BUILTIN_CASTS
        .iter()
        .find(|(_, s, t, ..)| *s == source && *t == target)
    {
        Some((_, _, _, func, _, b'f')) if *func != 0 => Some(1),
        Some((_, _, _, _, _, b'i')) => Some(2),
        Some(_) => None,
        None if sc == 'S' || tc == 'S' => Some(2),
        None => None,
    }
}

/// `coerce_type_typmod`'s charge, in `cpu_operator_cost` units, for
/// applying a type modifier to a value of built-in type `oid`: its
/// length-coercion function, the `pg_cast` row from the type to itself
/// (`varchar(varchar, int4, bool)`, `numeric(numeric, int4)`), at
/// `procost` 1; none for a type without one.
pub fn length_coercion_cost(oid: i64) -> usize {
    usize::from(
        BUILTIN_CASTS
            .iter()
            .any(|(_, s, t, f, _, _)| *s == oid && *t == oid && *f != 0),
    )
}

/// [`explicit_cast_cost`] for the coercion an operator adds to an operand
/// of type `source` to make it its input type `target`: none where the two
/// are one type or binary coercible (a RelabelType costs nothing).
pub fn coercion_cost(source: i64, target: i64) -> Option<usize> {
    if source == target
        || BUILTIN_CASTS
            .iter()
            .any(|(_, s, t, _, _, m)| *s == source && *t == target && *m == b'b')
    {
        return Some(0);
    }
    explicit_cast_cost(source, target)
}

/// Does PostgreSQL refuse `x::target` for an `x` of type `source`, both
/// spelled as the planner spells them? It does when both are built-in scalar
/// types, they differ, there is no `pg_cast` row between them, and neither
/// is of the string category -- `find_coercion_pathway`'s automatic I/O
/// conversion covers a cast to or from a string type, and nothing else -- or
/// `x` is an array or an enum and `target` a scalar that is no string.
/// Pseudo-types, `unknown`, user and extension types are left to
/// their own rules (answered `false`).
pub fn refused(source: &str, target: &str) -> bool {
    if target.ends_with("[]") {
        return false;
    }
    // An array or an enum has a cast to the string types only.
    if source.ends_with("[]") || crate::enum_order::enum_labels(source).is_some() {
        return crate::pgtypes::oid_of_name(target)
            .filter(|t| *t < 16384)
            .and_then(crate::funcsig::category_of_oid)
            .is_some_and(|c| !matches!(c, 'A' | 'S' | 'P' | 'X'))
            && crate::user_casts::find(source, target).is_none();
    }
    let (Some(s), Some(t)) = (
        crate::pgtypes::oid_of_name(source),
        crate::pgtypes::oid_of_name(target),
    ) else {
        return false;
    };
    if s == t || s >= 16384 || t >= 16384 {
        return false;
    }
    let (Some(sc), Some(tc)) = (
        crate::funcsig::category_of_oid(s),
        crate::funcsig::category_of_oid(t),
    ) else {
        return false;
    };
    if matches!(sc, 'S' | 'P' | 'X') || matches!(tc, 'S' | 'P' | 'X') {
        return false;
    }
    if crate::user_casts::find(source, target).is_some() {
        return false;
    }
    !exists(s, t)
}

/// Is the node `transformTypeCast` builds for `x::target`, over an `x` of
/// type `source` (a known type, not `unknown`), a FuncExpr at the top?
/// `typmod` is the declared modifier, -1 for none. `coerce_to_target_type`
/// reduces both types to their base types and asks `find_coercion_pathway`:
/// a `pg_cast` row with method `f` is a FuncExpr, `b` a RelabelType, `i` or
/// no row (an I/O conversion, an array coercion) something else. A modifier
/// then runs the type's length coercion (its own `pg_cast` row, `varchar`
/// to `varchar` by `varchar(varchar, int4, bool)`), a FuncExpr above all of
/// it, and a cast to a domain puts a CoerceToDomain on top. ruleutils'
/// `get_rule_sortgroupclause` parenthesises a FuncExpr sort item in either
/// print mode (RP-1094). The caller handles a same-type cast with no
/// modifier, which builds no node at all.
pub fn explicit_cast_is_function(source: &str, target: &str, typmod: i32) -> bool {
    if crate::domains::base_type_and_typmod(target).is_some() {
        return false;
    }
    let oid = crate::user_casts::type_oid;
    let Some(t) = oid(target) else {
        return false;
    };
    let method = |s: i64, t: i64| {
        BUILTIN_CASTS
            .iter()
            .find(|(_, cs, ct, ..)| *cs == s && *ct == t)
            .map(|(.., m)| *m as char)
    };
    if typmod >= 0 {
        return method(t, t) == Some('f');
    }
    let source =
        crate::domains::base_type_and_typmod(source).map_or_else(|| source.to_string(), |b| b.0);
    let Some(s) = oid(&source) else {
        return false;
    };
    if s == t {
        return false;
    }
    match method(s, t) {
        Some(m) => m == 'f',
        None => crate::user_casts::find(&source, target).is_some_and(|c| c.method == 'f'),
    }
}

#[cfg(test)]
mod tests {
    use super::explicit_cast_cost;

    /// The casts PostgreSQL 15.20 builds as a FuncExpr, which a view's
    /// ORDER BY prints parenthesised (RP-1094).
    #[test]
    fn explicit_casts_that_are_functions() {
        use super::explicit_cast_is_function as f;
        // name to text: `text(name)`; name to varchar: `varchar(name)`.
        assert!(f("name", "text", -1));
        assert!(f("name", "varchar", -1));
        // int2 to int8, float4 to int4: cast functions.
        assert!(f("int2", "int8", -1));
        assert!(f("float4", "int4", -1));
        // "char" to text: `text("char")`.
        assert!(f("char", "text", -1));
        // int2 to text: an I/O conversion; oid to regclass: binary.
        assert!(!f("int2", "text", -1));
        assert!(!f("oid", "regclass", -1));
        assert!(!f("text", "varchar", -1));
        // A modifier runs the length coercion: `varchar(10)`, `numeric(5,1)`.
        assert!(f("text", "varchar", 14));
        assert!(f("int2", "numeric", 327_685));
    }

    /// `cost_qual_eval` of a cast, as PostgreSQL 15.19 prices a join
    /// filter holding one (RP-354): a cast function one call, an I/O
    /// conversion two, a binary-coercible or same-type cast not priced.
    #[test]
    fn explicit_cast_costs() {
        // text to int4: no pg_cast row, text is a string type.
        assert_eq!(explicit_cast_cost(25, 23), Some(2));
        // int4 to text: the same, the other way.
        assert_eq!(explicit_cast_cost(23, 25), Some(2));
        // int4 to int8: `int8(int4)`.
        assert_eq!(explicit_cast_cost(23, 20), Some(1));
        // varchar to text: binary coercible.
        assert_eq!(explicit_cast_cost(1043, 25), None);
        assert_eq!(explicit_cast_cost(23, 23), None);
        // int4 to date: no cast at all.
        assert_eq!(explicit_cast_cost(23, 1082), None);
    }

    /// An operator's coercion of its operand: none where the types agree
    /// or are binary coercible, the cast function's call otherwise.
    #[test]
    fn operator_coercion_costs() {
        use super::coercion_cost;
        assert_eq!(coercion_cost(23, 23), Some(0));
        // varchar to text: binary coercible.
        assert_eq!(coercion_cost(1043, 25), Some(0));
        // int4 to numeric: `numeric(int4)`.
        assert_eq!(coercion_cost(23, 1700), Some(1));
        // int4 to date: no cast at all.
        assert_eq!(coercion_cost(23, 1082), None);
    }
}
