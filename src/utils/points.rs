// Points calculation system
// Ported from utils/points.js

/// Calculate points for a given media type and amount
pub fn calculate_points(media_type: &str, amount: f64) -> i64 {
    let multiplier = match media_type {
        "visual_novel" | "reading" => 0.0028571428571429,
        "manga" => 0.25,
        "anime" => 13.0,
        "book" => 1.0,
        "reading_time" | "listening" => 0.67,
        _ => 1.0,
    };

    (amount * multiplier).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anime_points() {
        assert_eq!(calculate_points("anime", 1.0), 13);
        assert_eq!(calculate_points("anime", 12.0), 156);
    }

    #[test]
    fn test_manga_points() {
        assert_eq!(calculate_points("manga", 100.0), 25);
    }

    #[test]
    fn test_vn_points() {
        // ~350 chars should be ~1 point
        assert_eq!(calculate_points("visual_novel", 350.0), 1);
        assert_eq!(calculate_points("visual_novel", 35000.0), 100);
    }

    #[test]
    fn test_unknown_type() {
        // Unknown types get multiplier of 1.0
        assert_eq!(calculate_points("unknown", 100.0), 100);
    }
}
