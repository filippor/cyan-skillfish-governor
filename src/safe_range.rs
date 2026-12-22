use crate::app_error::Result;
use std::ops::RangeInclusive;

pub fn safe_range(
    allowed: &RangeInclusive<u32>,
    scaling: &RangeInclusive<u32>,
) -> RangeInclusive<u32> {
    *allowed.start().max(scaling.start())..=*allowed.end()
}

pub fn check_frequency(what: &str, frequency: u32, safe: &RangeInclusive<u32>) -> Result<()> {
    if safe.contains(&frequency) {
        return Ok(());
    }
    Err(format!(
        "{what} {frequency} out of allowed range {}..={} MHz",
        safe.start(),
        safe.end()
    )
    .into())
}

pub fn check_range_request(min: u32, max: u32, safe: &RangeInclusive<u32>) -> Result<()> {
    if min != 0 {
        check_frequency("min", min, safe)?;
    }
    if max != 0 {
        check_frequency("max", max, safe)?;
    }
    if min != 0 && max != 0 && min > max {
        return Err(format!("invalid range: min {min} > max {max}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAFE: RangeInclusive<u32> = 1000..=2000;

    #[test]
    fn safe_range_starts_at_the_scaling_minimum() {
        assert_eq!(safe_range(&(500..=2000), &(1000..=1850)), 1000..=2000);
    }

    #[test]
    fn safe_range_keeps_the_allowed_minimum_when_it_is_higher() {
        assert_eq!(safe_range(&(1000..=2000), &(500..=1850)), 1000..=2000);
    }

    #[test]
    fn frequencies_inside_the_safe_range_are_accepted() {
        assert!(check_frequency("fixed frequency", 1000, &SAFE).is_ok());
        assert!(check_frequency("fixed frequency", 2000, &SAFE).is_ok());
    }

    #[test]
    fn frequencies_below_the_safe_range_are_refused() {
        let err = check_frequency("fixed frequency", 500, &SAFE).unwrap_err();

        assert_eq!(
            err.to_string(),
            "fixed frequency 500 out of allowed range 1000..=2000 MHz"
        );
    }

    #[test]
    fn frequencies_above_the_safe_range_are_refused() {
        assert!(check_frequency("fixed frequency", 2100, &SAFE).is_err());
    }

    #[test]
    fn open_bounds_are_accepted() {
        assert!(check_range_request(0, 0, &SAFE).is_ok());
        assert!(check_range_request(1200, 0, &SAFE).is_ok());
        assert!(check_range_request(0, 1600, &SAFE).is_ok());
        assert!(check_range_request(1200, 1600, &SAFE).is_ok());
    }

    #[test]
    fn a_maximum_below_the_safe_range_is_refused() {
        let err = check_range_request(0, 500, &SAFE).unwrap_err();

        assert_eq!(
            err.to_string(),
            "max 500 out of allowed range 1000..=2000 MHz"
        );
    }

    #[test]
    fn a_minimum_below_the_safe_range_is_refused() {
        let err = check_range_request(500, 1500, &SAFE).unwrap_err();

        assert_eq!(
            err.to_string(),
            "min 500 out of allowed range 1000..=2000 MHz"
        );
    }

    #[test]
    fn a_minimum_above_the_maximum_is_refused() {
        let err = check_range_request(1600, 1200, &SAFE).unwrap_err();

        assert_eq!(err.to_string(), "invalid range: min 1600 > max 1200");
    }
}
