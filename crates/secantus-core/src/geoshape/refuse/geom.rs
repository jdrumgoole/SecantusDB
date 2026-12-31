//! Section G: places and arcs on the unit sphere.

pub type V = [f64; 3];

const DEG: f64 = std::f64::consts::PI / 180.0;

/// G1: vector for a position given (lng, lat) in degrees.
pub fn place(lng: f64, lat: f64) -> V {
    let rlat = lat * DEG;
    let rlng = lng * DEG;
    [rlat.cos() * rlng.cos(), rlat.cos() * rlng.sin(), rlat.sin()]
}

/// G1: identical place (exact double equality; 0 == -0 naturally).
pub fn same(a: &V, b: &V) -> bool {
    a[0] == b[0] && a[1] == b[1] && a[2] == b[2]
}

/// G1: antipodal (all three exactly negated).
pub fn opposite(a: &V, b: &V) -> bool {
    a[0] == -b[0] && a[1] == -b[1] && a[2] == -b[2]
}

/// Recover [lat, lng] in degrees from a vector (for message text).
pub fn latlng(v: &V) -> (f64, f64) {
    let lat = v[2].asin() / DEG;
    let lng = v[1].atan2(v[0]) / DEG;
    (lat, lng)
}

/// Render a place as `[lat, lng]`, 7 decimals.
pub fn fmt_place(v: &V) -> String {
    let (lat, lng) = latlng(v);
    format!("[{:.7}, {:.7}]", lat, lng)
}

fn det3(a: &V, b: &V, c: &V) -> f64 {
    a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
        + a[2] * (b[0] * c[1] - b[1] * c[0])
}

fn key_le(p: &V, q: &V) -> bool {
    // lexicographic (x,y,z) <=
    (p[0], p[1], p[2]) <= (q[0], q[1], q[2])
}

/// G2: side(a,b,c) = sign of determinant with the exact tie rule.
pub fn side(a: &V, b: &V, c: &V) -> i32 {
    let d = det3(a, b, c);
    if d > 0.0 {
        return 1;
    }
    if d < 0.0 {
        return -1;
    }
    // tie: sort the three by (x,y,z), count swaps
    let mut arr = [*a, *b, *c];
    let mut swaps = 0i32;
    // insertion sort counting swaps
    for i in 1..3 {
        let mut j = i;
        while j > 0 && !key_le(&arr[j - 1], &arr[j]) {
            arr.swap(j - 1, j);
            swaps += 1;
            j -= 1;
        }
    }
    let s1 = &arr[1];
    let s2 = &arr[2];
    let terms = [
        s1[0] * s2[1] - s1[1] * s2[0],
        s1[1] * s2[2] - s1[2] * s2[1],
        s1[2] * s2[0] - s1[0] * s2[2],
    ];
    let mut sign = 0i32;
    for t in terms {
        if t > 0.0 {
            sign = 1;
            break;
        }
        if t < 0.0 {
            sign = -1;
            break;
        }
    }
    if swaps % 2 == 1 {
        sign = -sign;
    }
    sign
}

/// G2: arcs ab and cd (no shared endpoint) cross.
pub fn arcs_cross(a: &V, b: &V, c: &V, d: &V) -> bool {
    let s1 = side(a, c, b);
    let s2 = side(c, b, d);
    let s3 = side(b, d, a);
    let s4 = side(d, a, c);
    s1 == s2 && s2 == s3 && s3 == s4
}
