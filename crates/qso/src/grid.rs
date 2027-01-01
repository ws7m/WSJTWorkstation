//! Distance and direction between grid locators.

const KM_PER_MILE: f64 = 1.609344;

/// Latitude and longitude, in degrees, of the middle of a grid locator with 4
/// or 6 characters.
fn middle(grid: &str) -> Option<(f64, f64)> {
    let b = grid.to_ascii_uppercase().into_bytes();
    let n = |i: usize, first: u8, count: u8| {
        let v = b.get(i)?.checked_sub(first)?;
        (v < count).then_some(f64::from(v))
    };
    let mut lon = n(0, b'A', 18)? * 20.0 + n(2, b'0', 10)? * 2.0 - 180.0;
    let mut lat = n(1, b'A', 18)? * 10.0 + n(3, b'0', 10)? - 90.0;
    match b.len() {
        4 => (lon, lat) = (lon + 1.0, lat + 0.5),
        6 => {
            lon += (n(4, b'A', 24)? + 0.5) / 12.0;
            lat += (n(5, b'A', 24)? + 0.5) / 24.0;
        }
        _ => return None,
    }
    Some((lat, lon))
}

/// Distance in miles, and direction in degrees clockwise from true north, of
/// the shortest path from one grid to another. `None` if either grid is not
/// valid, or the other is the same square, where the direction means nothing.
pub fn path(from: &str, to: &str) -> Option<(f64, f64)> {
    let ((lat1, lon1), (lat2, lon2)) = (middle(from)?, middle(to)?);
    let shared = from.len().min(to.len());
    if from[..shared].eq_ignore_ascii_case(&to[..shared]) {
        return None;
    }
    // Vincenty's formula on the WGS 84 ellipsoid.
    let (a, f) = (6378.137_f64, 1.0 / 298.257223563);
    let b = a * (1.0 - f);
    let (u1, u2) = (((1.0 - f) * lat1.to_radians().tan()).atan(), ((1.0 - f) * lat2.to_radians().tan()).atan());
    let ((su1, cu1), (su2, cu2)) = (u1.sin_cos(), u2.sin_cos());
    let l = (lon2 - lon1).to_radians();
    let mut lambda = l;
    for _ in 0..100 {
        let (sl, cl) = lambda.sin_cos();
        let (x, y) = (cu2 * sl, cu1 * su2 - su1 * cu2 * cl);
        let ss = x.hypot(y);
        let cs = su1 * su2 + cu1 * cu2 * cl;
        let sigma = ss.atan2(cs);
        let sa = cu1 * cu2 * sl / ss;
        let c2a = 1.0 - sa * sa;
        let cm = if c2a > 1e-12 { cs - 2.0 * su1 * su2 / c2a } else { 0.0 };
        let c = f / 16.0 * c2a * (4.0 + f * (4.0 - 3.0 * c2a));
        let before = lambda;
        lambda = l + (1.0 - c) * f * sa * (sigma + c * ss * (cm + c * cs * (2.0 * cm * cm - 1.0)));
        if (lambda - before).abs() < 1e-11 {
            let u = c2a * (a * a - b * b) / (b * b);
            let big_a = 1.0 + u / 16384.0 * (4096.0 + u * (u * (320.0 - 175.0 * u) - 768.0));
            let big_b = u / 1024.0 * (256.0 + u * (u * (74.0 - 47.0 * u) - 128.0));
            let d = big_b
                * ss
                * (cm
                    + big_b / 4.0
                        * (cs * (2.0 * cm * cm - 1.0)
                            - big_b / 6.0 * cm * (4.0 * ss * ss - 3.0) * (4.0 * cm * cm - 3.0)));
            return Some((b * big_a * (sigma - d) / KM_PER_MILE, x.atan2(y).to_degrees().rem_euclid(360.0)));
        }
    }
    // Nearly opposite sides of the Earth, where that does not settle: a sphere
    // is close enough.
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let (x, y) = (p2.cos() * l.sin(), p1.cos() * p2.sin() - p1.sin() * p2.cos() * l.cos());
    let angle = x.hypot(y).atan2(p1.sin() * p2.sin() + p1.cos() * p2.cos() * l.cos());
    Some((6371.009 * angle / KM_PER_MILE, x.atan2(y).to_degrees().rem_euclid(360.0)))
}

/// Distance and true direction as shown after a CQ: "  785.5 mi, 045 deg".
/// Always the same length, so that a list of them lines up.
pub fn describe_path(from: &str, to: &str) -> Option<String> {
    let (miles, degrees) = path(from, to)?;
    Some(format!("{miles:>7.1} mi, {:03} deg", degrees.round() as u32 % 360))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_middle() {
        assert_eq!(middle("FN42"), Some((42.5, -71.0)));
        assert_eq!(middle("JJ00"), Some((0.5, 1.0)));
        let (lat, lon) = middle("FN42ab").unwrap();
        assert!((lat - 42.0625).abs() < 1e-9 && (lon + 71.958333).abs() < 1e-5);
        for bad in ["", "FN4", "FN42a", "ZZ42", "FN42zz", "é42x"] {
            assert_eq!(middle(bad), None, "{bad}");
        }
    }

    #[test]
    fn directions() {
        let degrees = |a, b| path(a, b).unwrap().1.round() as u32 % 360;
        assert_eq!(degrees("FN42", "FN52"), 90 - 1); // a great circle starts slightly north
        assert_eq!((degrees("FN42", "FN43"), degrees("FN42", "FN41")), (0, 180));
        // The short way, across the date line.
        assert!(path("RL00", "AL00").unwrap().0 < 1400.0);
        assert!((60..120).contains(&degrees("RL00", "AL00")));
    }

    #[test]
    fn shows_three_digits_and_never_360() {
        let text = describe_path("FN42", "FN43").unwrap();
        assert!(text.starts_with("   69.") && text.ends_with(" mi, 000 deg"), "{text}");
        assert_eq!(text.len(), describe_path("FN42", "OF87").unwrap().len());
        assert_eq!(describe_path("FN42ab", "FN42"), None);
        assert_eq!(describe_path("", "FN42"), None);
        // Every square gives a sensible answer, even on the far side.
        for lon in b'A'..=b'R' {
            for lat in b'A'..=b'R' {
                for d in 0..100 {
                    let g = format!("{}{}{d:02}", lon as char, lat as char);
                    if let Some((miles, deg)) = path("FN42", &g) {
                        assert!((40.0..12_450.0).contains(&miles) && (0.0..360.0).contains(&deg), "{g} {miles} {deg}");
                    }
                }
            }
        }
    }
}
