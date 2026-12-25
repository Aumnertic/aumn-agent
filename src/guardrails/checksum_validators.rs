use serde::{Deserialize, Serialize};

/// Payment card brand identified from IIN/BIN prefix and digit length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaymentCardBrand {
    Visa,
    Mastercard,
    AmericanExpress,
    Discover,
    Jcb,
    UnionPay,
    DinersClub,
    GenericLuhn,
}

/// Validates a numeric PAN string (ignoring spaces and hyphens) using the ISO/IEC 7812 Luhn mod-10 algorithm.
pub fn validate_luhn(raw: &str) -> bool {
    let mut digits = Vec::with_capacity(19);
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch as u8 - b'0');
        } else if ch == ' ' || ch == '-' {
            continue;
        } else {
            return false;
        }
    }
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    // Reject trivial all-identical digits such as `0000-0000-0000-0000`
    if digits.iter().all(|&d| d == digits[0]) {
        return false;
    }

    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = u32::from(d);
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum % 10 == 0
}

/// Identifies the payment card issuer brand if `raw` passes Luhn validation and matches known BIN/IIN ranges.
pub fn classify_payment_card(raw: &str) -> Option<PaymentCardBrand> {
    if !validate_luhn(raw) {
        return None;
    }
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let len = digits.len();
    let p2: u32 = digits.get(0..2)?.parse().ok()?;
    let p4: u32 = digits.get(0..4)?.parse().ok()?;

    if digits.starts_with('4') && matches!(len, 13 | 16 | 19) {
        return Some(PaymentCardBrand::Visa);
    }
    if len == 16 && ((51..=55).contains(&p2) || (2221..=2720).contains(&p4)) {
        return Some(PaymentCardBrand::Mastercard);
    }
    if len == 15 && (p2 == 34 || p2 == 37) {
        return Some(PaymentCardBrand::AmericanExpress);
    }
    if (16..=19).contains(&len) && (digits.starts_with("6011") || digits.starts_with("65") || (644..=649).contains(&(p4 / 10))) {
        return Some(PaymentCardBrand::Discover);
    }
    if (16..=19).contains(&len) && (3528..=3589).contains(&p4) {
        return Some(PaymentCardBrand::Jcb);
    }
    if (16..=19).contains(&len) && digits.starts_with("62") {
        return Some(PaymentCardBrand::UnionPay);
    }
    if len == 14 && ((300..=305).contains(&(p4 / 10)) || p2 == 36 || p2 == 38) {
        return Some(PaymentCardBrand::DinersClub);
    }
    Some(PaymentCardBrand::GenericLuhn)
}

/// Validates an ISO 13616 International Bank Account Number (IBAN) using country-specific length tables and MOD 97-10.
pub fn validate_iban(raw: &str) -> bool {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if !(15..=34).contains(&cleaned.len()) {
        return false;
    }
    if !cleaned.chars().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let bytes = cleaned.as_bytes();
    if !bytes[0].is_ascii_uppercase()
        || !bytes[1].is_ascii_uppercase()
        || !bytes[2].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
    {
        return false;
    }

    let country = &cleaned[0..2];
    if let Some(expected_len) = iban_expected_country_length(country)
        && cleaned.len() != expected_len
    {
        return false;
    }

    // Rearrange: move first 4 chars to end, expand `A..Z` -> `10..35`, compute streaming mod 97 == 1
    let rearranged = format!("{}{}", &cleaned[4..], &cleaned[0..4]);
    let mut remainder: u32 = 0;
    for ch in rearranged.chars() {
        if ch.is_ascii_digit() {
            remainder = (remainder * 10 + (ch as u32 - b'0' as u32)) % 97;
        } else {
            let val = (ch as u32 - b'A' as u32) + 10;
            remainder = (remainder * 100 + val) % 97;
        }
    }
    remainder == 1
}

/// Validates a 9-digit US ABA Routing Transit Number (`3*(d1+d4+d7) + 7*(d2+d5+d8) + (d3+d6+d9) == 0 mod 10`).
pub fn validate_us_aba_routing(raw: &str) -> bool {
    let digits: Vec<u32> = raw
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .map(|c| c.to_digit(10))
        .collect::<Option<Vec<u32>>>()
        .unwrap_or_default();

    if digits.len() != 9 {
        return false;
    }
    let prefix = digits[0] * 10 + digits[1];
    let valid_fed_prefix = (0..=12).contains(&prefix)
        || (21..=32).contains(&prefix)
        || (61..=72).contains(&prefix)
        || prefix == 80;
    if !valid_fed_prefix {
        return false;
    }
    let checksum = 3 * (digits[0] + digits[3] + digits[6])
        + 7 * (digits[1] + digits[4] + digits[7])
        + (digits[2] + digits[5] + digits[8]);
    checksum > 0 && checksum % 10 == 0
}

/// Validates a US Social Security Number format (`AAA-GG-SSSS`), rejecting SSA unassigned/invalid blocks (`000`, `666`, `900..999`).
pub fn validate_us_ssn_structure(raw: &str) -> bool {
    let parts: Vec<&str> = if raw.contains('-') {
        raw.split('-').collect()
    } else if raw.len() == 9 && raw.chars().all(|c| c.is_ascii_digit()) {
        vec![&raw[0..3], &raw[3..5], &raw[5..9]]
    } else {
        return false;
    };

    if parts.len() != 3 || parts[0].len() != 3 || parts[1].len() != 2 || parts[2].len() != 4 {
        return false;
    }
    if !parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) {
        return false;
    }
    let area: u16 = parts[0].parse().unwrap_or(0);
    let group: u16 = parts[1].parse().unwrap_or(0);
    let serial: u16 = parts[2].parse().unwrap_or(0);

    if area == 0 || area == 666 || area >= 900 || group == 0 || serial == 0 {
        return false;
    }
    // Reject well-known sequential placeholder `123-45-6789`
    !(area == 123 && group == 45 && serial == 6789)
}

/// Validates an 18-character PRC Resident Identity Number (`GB 11643-1999` ISO 7064 MOD 11-2 check character).
pub fn validate_cn_resident_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() != 18 {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if !bytes[..17].iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let year: u16 = trimmed[6..10].parse().unwrap_or(0);
    let month: u8 = trimmed[10..12].parse().unwrap_or(0);
    let day: u8 = trimmed[12..14].parse().unwrap_or(0);
    if !(1900..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }

    const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECK_CHARS: [u8; 11] = [b'1', b'0', b'X', b'9', b'8', b'7', b'6', b'5', b'4', b'3', b'2'];

    let mut sum = 0u32;
    for (i, &w) in WEIGHTS.iter().enumerate() {
        sum += u32::from(bytes[i] - b'0') * w;
    }
    let expected = CHECK_CHARS[(sum % 11) as usize];
    bytes[17].to_ascii_uppercase() == expected
}

/// Validates a Verhoeff dihedral-group D5 checksum digit (used by Aadhaar 12-digit IDs).
pub fn validate_verhoeff(raw: &str) -> bool {
    const D_TABLE: [[usize; 10]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 2, 3, 4, 0, 6, 7, 8, 9, 5],
        [2, 3, 4, 0, 1, 7, 8, 9, 5, 6],
        [3, 4, 0, 1, 2, 8, 9, 5, 6, 7],
        [4, 0, 1, 2, 3, 9, 5, 6, 7, 8],
        [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
        [6, 5, 9, 8, 7, 1, 0, 4, 3, 2],
        [7, 6, 5, 9, 8, 2, 1, 0, 4, 3],
        [8, 7, 6, 5, 9, 3, 2, 1, 0, 4],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
    ];
    const P_TABLE: [[usize; 10]; 8] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 5, 7, 6, 2, 8, 3, 0, 9, 4],
        [5, 8, 0, 3, 7, 9, 6, 1, 4, 2],
        [8, 9, 1, 6, 0, 4, 3, 5, 2, 7],
        [9, 4, 5, 3, 1, 2, 6, 8, 7, 0],
        [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
        [2, 7, 9, 3, 8, 0, 6, 4, 1, 5],
        [7, 0, 4, 6, 9, 1, 3, 2, 5, 8],
    ];

    let mut digits = Vec::new();
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            digits.push((ch as u8 - b'0') as usize);
        } else if ch == ' ' || ch == '-' {
            continue;
        } else {
            return false;
        }
    }
    if digits.len() < 4 {
        return false;
    }
    let mut c = 0usize;
    for (i, &digit) in digits.iter().rev().enumerate() {
        c = D_TABLE[c][P_TABLE[i % 8][digit]];
    }
    c == 0
}

fn iban_expected_country_length(country: &str) -> Option<usize> {
    let len = match country {
        "NO" => 15,
        "BE" => 16,
        "DK" | "FI" | "FO" | "GL" | "NL" => 18,
        "MK" | "SI" => 19,
        "AT" | "BA" | "EE" | "KZ" | "LT" | "LU" | "XK" => 20,
        "CH" | "CR" | "HR" | "LI" | "LV" => 21,
        "BG" | "BH" | "DE" | "GB" | "GE" | "IE" | "ME" | "RS" => 22,
        "AE" | "GI" | "IL" | "IQ" | "TL" => 23,
        "AD" | "CZ" | "ES" | "MD" | "PK" | "RO" | "SA" | "SE" | "SK" | "VG" | "TN" => 24,
        "PT" => 25,
        "IS" | "TR" => 26,
        "FR" | "GR" | "IT" | "MC" | "MR" | "SM" => 27,
        "AL" | "AZ" | "BY" | "CY" | "DO" | "GT" | "HU" | "LB" | "PL" | "SV" => 28,
        "BR" | "EG" | "PS" | "QA" | "UA" => 29,
        "JO" | "KW" | "MU" => 30,
        "MT" => 31,
        _ => return None,
    };
    Some(len)
}
