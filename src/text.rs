//! Short ways to write sizes, times and names.

pub fn span(seconds: f64) -> String {
    let minutes = (seconds.max(0.0) / 60.0) as u64;
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h {:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1440, minutes % 1440 / 60),
    }
}

pub fn amount(gib: f64) -> String {
    if gib >= 1024.0 {
        format!("{:.2} TiB", gib / 1024.0)
    } else if gib >= 9.95 {
        format!("{gib:.0} GiB")
    } else {
        format!("{gib:.1} GiB")
    }
}

pub fn count(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn folders(number: usize) -> String {
    format!("{} folder{}", count(number), if number == 1 { "" } else { "s" })
}

/// Cuts the middle out of a name that does not fit, keeping both ends.
pub fn clip(text: &str, width: usize) -> String {
    let length = text.chars().count();
    if length <= width {
        return text.to_owned();
    }
    if width < 3 {
        return text.chars().take(width).collect();
    }
    let head = width * 3 / 5;
    let tail = width - 1 - head;
    text.chars().take(head).chain(['…']).chain(text.chars().skip(length - tail)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!([span(59.0), span(3700.0), span(90000.0)], ["0m", "1h 01m", "1d 1h"]);
        assert_eq!([amount(0.04), amount(57.4), amount(1290.0)], ["0.0 GiB", "57 GiB", "1.26 TiB"]);
        assert_eq!([folders(0), folders(1), folders(1726)], ["0 folders", "1 folder", "1,726 folders"]);
        assert_eq!([count(7), count(1726), count(1_000_000)], ["7", "1,726", "1,000,000"]);
        for width in 0..12 {
            assert!(clip("naïve-folder-name", width).chars().count() <= width);
        }
        assert_eq!(clip("123456789012", 6), "123…12");
    }
}
