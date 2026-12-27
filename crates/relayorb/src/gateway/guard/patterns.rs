//! What personal data and secrets look like. Each pattern has a check for what a regular
//! expression can't see, such as a card number's last digit.

/// One way to write one kind of thing.
pub struct Pattern {
    pub kind: &'static str,
    /// What stands in for it, as in `[EMAIL_K7QD]`.
    pub tag: &'static str,
    /// Only ASCII classes, so that a stream can be followed letter by letter.
    pub regex: &'static str,
    /// Whether it must stand apart from letters and digits around it.
    pub apart: bool,
    pub check: fn(&str) -> bool,
    /// Words, one of which must come shortly before it.
    pub near: &'static [&'static str],
    /// Where the part to hide starts, for patterns that need what is before it.
    pub value: fn(&str) -> usize,
}

const fn plain(kind: &'static str, tag: &'static str, regex: &'static str) -> Pattern {
    Pattern {
        kind,
        tag,
        regex,
        apart: true,
        check: any,
        near: &[],
        value: whole,
    }
}

const fn checked(
    kind: &'static str,
    tag: &'static str,
    regex: &'static str,
    check: fn(&str) -> bool,
) -> Pattern {
    Pattern {
        check,
        ..plain(kind, tag, regex)
    }
}

const fn near(
    kind: &'static str,
    tag: &'static str,
    regex: &'static str,
    check: fn(&str) -> bool,
    near: &'static [&'static str],
) -> Pattern {
    Pattern {
        check,
        near,
        ..plain(kind, tag, regex)
    }
}

fn any(_: &str) -> bool {
    true
}

fn whole(_: &str) -> usize {
    0
}

fn digits(text: &str) -> Vec<u32> {
    text.chars()
        .filter_map(|letter| letter.to_digit(10))
        .collect()
}

fn varied(digits: &[u32]) -> bool {
    digits.iter().any(|digit| *digit != digits[0])
}

fn weighted(digits: &[u32], weights: &[u32]) -> u32 {
    digits
        .iter()
        .zip(weights)
        .map(|(digit, weight)| digit * weight)
        .sum()
}

fn luhn(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(place, digit)| match place % 2 {
            0 => *digit,
            _ if *digit > 4 => digit * 2 - 9,
            _ => digit * 2,
        })
        .sum();
    varied(digits) && sum.is_multiple_of(10)
}

fn card(text: &str) -> bool {
    card_shaped(text) && luhn(&digits(text))
}

/// Whether some issuer gives out numbers that start like this and are this long.
fn card_shaped(text: &str) -> bool {
    let digits = digits(text);
    let start = digits.iter().take(4).fold(0, |sum, digit| sum * 10 + digit);
    // Visa, Mastercard, American Express, Discover, Diners Club, JCB, UnionPay, Maestro and Mir.
    let issued = match digits.len() {
        13 => start / 1000 == 4,
        14 => matches!(start / 10, 300..=305 | 309 | 360..=369 | 380..=399),
        15 => matches!(start / 100, 34 | 37),
        16..=19 => {
            matches!(start / 1000, 4..=6)
                || matches!(start, 2200..=2720 | 3528..=3589 | 8100..=8171)
        }
        _ => false,
    };
    issued && varied(&digits)
}

fn iban(text: &str) -> bool {
    let text: String = text.chars().filter(char::is_ascii_alphanumeric).collect();
    let length = match text.get(..2) {
        Some("NO") => 15,
        Some("BE") => 16,
        Some("DK" | "FO" | "FI" | "GL" | "NL") => 18,
        Some("MK" | "SI") => 19,
        Some("AT" | "BA" | "EE" | "KZ" | "LT" | "LU" | "XK") => 20,
        Some("HR" | "LI" | "LV" | "CH") => 21,
        Some("BG" | "BH" | "CR" | "GE" | "IE" | "ME" | "DE" | "RS" | "GB" | "VA") => 22,
        Some("GI" | "IQ" | "IL" | "AE") => 23,
        Some("AD" | "CZ" | "MD" | "PK" | "RO" | "SA" | "SK" | "ES" | "SE" | "TN" | "VG") => 24,
        Some("PT" | "LY") => 25,
        Some("IS" | "TR") => 26,
        Some("FR" | "GR" | "IT" | "MC" | "SM") => 27,
        Some("AL" | "AZ" | "BY" | "CY" | "DO" | "GT" | "HU" | "LB" | "PL" | "SV") => 28,
        Some("BR" | "EG" | "PS" | "QA" | "UA") => 29,
        Some("JO" | "KW" | "MU") => 30,
        Some("MT" | "SC") => 31,
        Some("LC") => 32,
        _ => return false,
    };
    let rest = text[4..]
        .bytes()
        .chain(text[..4].bytes())
        .try_fold(0_u32, |rest, byte| {
            let value = char::from(byte).to_digit(36)?;
            Some(
                if value > 9 {
                    rest * 100 + value
                } else {
                    rest * 10 + value
                } % 97,
            )
        });
    text.len() == length && rest == Some(1)
}

fn ssn(text: &str) -> bool {
    let digits = digits(text);
    let number = |digits: &[u32]| digits.iter().fold(0, |sum, digit| sum * 10 + digit);
    let area = number(&digits[..3]);
    area != 0 && area != 666 && number(&digits[3..5]) != 0 && number(&digits[5..]) != 0
}

fn phone(text: &str) -> bool {
    let number = text.split(['x', 'X', 'e', 'E']).next().unwrap_or(text);
    let digits = digits(number);
    (7..=15).contains(&digits.len()) && varied(&digits)
}

fn sin(text: &str) -> bool {
    luhn(&digits(text))
}

fn nhs(text: &str) -> bool {
    let digits = digits(text);
    let rest = 11 - weighted(&digits, &[10, 9, 8, 7, 6, 5, 4, 3, 2]) % 11;
    varied(&digits) && rest % 11 == digits[9]
}

fn nino(text: &str) -> bool {
    let start = &text[..2];
    !matches!(start, "BG" | "GB" | "KN" | "NK" | "NT" | "TN" | "ZZ")
        && !start.contains(['D', 'F', 'I', 'Q', 'U', 'V'])
        && !start.ends_with('O')
}

fn cpf(text: &str) -> bool {
    let digits = digits(text);
    let check = |count: usize| {
        let weights: Vec<u32> = (2..=count as u32 + 1).rev().collect();
        weighted(&digits, &weights) * 10 % 11 % 10 == digits[count]
    };
    varied(&digits) && check(9) && check(10)
}

/// Spain's DNI and NIE.
fn dni(text: &str) -> bool {
    let text: String = text.chars().filter(char::is_ascii_alphanumeric).collect();
    let number = text[..text.len() - 1]
        .replace('X', "0")
        .replace('Y', "1")
        .replace('Z', "2");
    let letters = b"TRWAGMYFPDXBNJZSQVHLCKE";
    let expected = number
        .parse::<usize>()
        .ok()
        .map(|number| letters[number % 23]);
    expected == text.bytes().last()
}

/// France's social security number.
fn nir(text: &str) -> bool {
    let text: String = text.chars().filter(char::is_ascii_alphanumeric).collect();
    let number = text[..13].replace("2A", "19").replace("2B", "18");
    match (number.parse::<u64>(), text[13..].parse::<u64>()) {
        (Ok(number), Ok(key)) => 97 - number % 97 == key,
        _ => false,
    }
}

/// Italy's tax code.
fn codice(text: &str) -> bool {
    const ODD: [u32; 26] = [
        1, 0, 5, 7, 9, 13, 15, 17, 19, 21, 2, 4, 18, 20, 11, 3, 6, 8, 12, 14, 16, 10, 22, 25, 24,
        23,
    ];
    let bytes = text.as_bytes();
    let sum: u32 = bytes[..15]
        .iter()
        .enumerate()
        .map(|(place, byte)| {
            let value = match byte {
                b'0'..=b'9' => byte - b'0',
                _ => byte - b'A',
            };
            if place % 2 == 0 {
                ODD[usize::from(value)]
            } else {
                value.into()
            }
        })
        .sum();
    u32::from(bytes[15] - b'A') == sum % 26
}

/// India's Aadhaar number, by Verhoeff's method.
fn aadhaar(text: &str) -> bool {
    const TIMES: [[usize; 10]; 10] = [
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
    const TURN: [usize; 10] = [1, 5, 7, 6, 2, 8, 3, 0, 9, 4];
    let digits = digits(text);
    let sum = digits
        .iter()
        .rev()
        .enumerate()
        .fold(0, |sum, (place, digit)| {
            let turned = (0..place % 8).fold(*digit as usize, |digit, _| TURN[digit]);
            TIMES[sum][turned]
        });
    varied(&digits) && sum == 0
}

/// Germany's tax number: one digit appears two or three times, and the last one checks the rest.
fn steuer_id(text: &str) -> bool {
    let digits = digits(text);
    let product = digits[..10].iter().fold(10, |product, digit| {
        let sum = (digit + product) % 10;
        (if sum == 0 { 10 } else { sum }) * 2 % 11
    });
    digits[0] != 0 && varied(&digits) && (11 - product) % 10 == digits[10]
}

fn pesel(text: &str) -> bool {
    let digits = digits(text);
    let sum = weighted(&digits, &[1, 3, 7, 9, 1, 3, 7, 9, 1, 3]);
    varied(&digits) && (10 - sum % 10) % 10 == digits[10]
}

fn bsn(text: &str) -> bool {
    let digits = digits(text);
    let sum = weighted(&digits, &[9, 8, 7, 6, 5, 4, 3, 2]);
    varied(&digits) && sum % 11 == digits[8]
}

fn tfn(text: &str) -> bool {
    let digits = digits(text);
    varied(&digits) && weighted(&digits, &[1, 4, 3, 7, 5, 8, 6, 9, 10]).is_multiple_of(11)
}

fn routing(text: &str) -> bool {
    let digits = digits(text);
    varied(&digits) && weighted(&digits, &[3, 7, 1, 3, 7, 1, 3, 7, 1]).is_multiple_of(10)
}

/// Tells `12 Garden View` from `12 March at noon`.
fn no_date(text: &str) -> bool {
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let word = text
        .split([' ', ','])
        .find(|word| word.starts_with(|first: char| first.is_ascii_alphabetic()));
    let word = word.unwrap_or_default().to_ascii_lowercase();
    !matches!(
        word.as_str(),
        "january"
            | "february"
            | "march"
            | "april"
            | "june"
            | "july"
            | "august"
            | "september"
            | "october"
            | "november"
            | "december"
    ) && !months.contains(&word.as_str())
}

fn has_digit(text: &str) -> bool {
    text.bytes().any(|byte| byte.is_ascii_digit())
}

fn ip(text: &str) -> bool {
    text.parse::<std::net::IpAddr>()
        .is_ok_and(|address| !address.is_unspecified())
}

fn ipv6(text: &str) -> bool {
    text.matches(':').count() >= 3 && ip(text)
}

const PHONE: &[&str] = &[
    "phone",
    "tel",
    "call",
    "mobile",
    "cell",
    "fax",
    "contact",
    "whatsapp",
    "reach",
    "dial",
    "sms",
    "text me",
    "telefon",
    "téléphone",
    "teléfono",
    "handy",
    "portable",
    "hotline",
    "ring",
];
const SSN: &[&str] = &[
    "ssn",
    "social security",
    "social-security",
    "tax id",
    "taxpayer",
    "itin",
];
const CARD: &[&str] = &[
    "credit card",
    "credit-card",
    "creditcard",
    "credit/debit card",
    "debit card",
    "creditdebitcard",
    "debitcard",
    "card number",
    "cardnumber",
    "card no",
    "kreditkarte",
    "carte de crédit",
    "carte bancaire",
    "tarjeta",
    "carta di credito",
];
const LIVES: &[&str] = &[
    "address",
    "lives at",
    "live at",
    "living at",
    "residing at",
    "resides at",
    "resident of",
    "located at",
    "home at",
    "property at",
    "ship to",
    "deliver to",
    "bill to",
];
const KEY: &[&str] = &[
    "api key",
    "api-key",
    "api_key",
    "apikey",
    "api keys",
    "access token",
    "access key",
    "secret key",
    "client secret",
    "auth token",
    "secret token",
];
const BIRTH: &[&str] = &[
    "dateofbirth",
    "birthdate",
    "born",
    "birth",
    "dob",
    "d.o.b",
    "geboren",
    "naissance",
    "né le",
    "née le",
    "nacimiento",
    "nacido",
    "nascita",
    "nato il",
    "nata il",
];
const ACCOUNT: &[&str] = &["account", "acct", "a/c", "konto", "compte", "cuenta"];

/// Personal data. Where two could match, the first one wins.
pub const PERSONAL: &[Pattern] = &[
    Pattern {
        apart: false,
        ..plain(
            "email",
            "EMAIL",
            r"[A-Za-z0-9][A-Za-z0-9._%+'-]{0,63}@(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,62}[A-Za-z0-9])?\.){1,6}[A-Za-z]{2,24}",
        )
    },
    checked("credit_card", "CARD", r"\d(?:[ -]?\d){12,18}", card),
    // Next to the word, a number with a typo is still someone's card.
    near(
        "credit_card",
        "CARD",
        r"\d(?:[ -]?\d){12,18}",
        card_shaped,
        CARD,
    ),
    checked(
        "iban",
        "IBAN",
        r"[A-Z]{2}\d{2}(?:[ -]?[A-Z0-9]{1,4}){3,8}",
        iban,
    ),
    checked("us_ssn", "SSN", r"\d{3}-\d{2}-\d{4}", ssn),
    near("us_ssn", "SSN", r"\d{3}[ .-]?\d{2}[ .-]?\d{4}", ssn, SSN),
    near("us_ssn", "SSN", r"\d{3}[ .-]\d{3}[ .-]\d{3}", ssn, SSN),
    // Includes the numbers that Britain gives out for a while, such as TN 12 05 65 F.
    near(
        "national_id",
        "ID",
        r"[A-Z]{2} ?\d{2} ?\d{2} ?\d{2} ?[A-Z]",
        any,
        &[
            "national insurance",
            "nino",
            "ni number",
            "ssn",
            "social security",
        ],
    ),
    checked(
        "national_id",
        "ID",
        r"[A-Z]{6}\d{2}[A-EHLMPR-T]\d{2}[A-Z]\d{3}[A-Z]",
        codice,
    ),
    checked(
        "national_id",
        "ID",
        r"[A-CEGHJ-PR-TW-Z]{2} ?\d{2} ?\d{2} ?\d{2} ?[A-D]",
        nino,
    ),
    checked(
        "national_id",
        "ID",
        r"[12] ?\d{2} ?(?:0[1-9]|1[0-2]) ?(?:\d{2}|2[AB]) ?\d{3} ?\d{3} ?\d{2}",
        nir,
    ),
    checked("national_id", "ID", r"\d{3}\.\d{3}\.\d{3}-\d{2}", cpf),
    checked(
        "national_id",
        "ID",
        r"(?:\d{8}|[XYZ]\d{7})-?[A-HJ-NP-TV-Z]",
        dni,
    ),
    near("national_id", "ID", r"\d{11}", cpf, &["cpf"]),
    near(
        "national_id",
        "ID",
        r"\d{3} ?\d{3} ?\d{4}",
        nhs,
        &["nhs", "health service"],
    ),
    near(
        "national_id",
        "ID",
        r"\d{3}[ -]?\d{3}[ -]?\d{3}",
        sin,
        &["sin", "social insurance", "assurance sociale"],
    ),
    near(
        "national_id",
        "ID",
        r"\d{4}[ -]?\d{4}[ -]?\d{4}",
        aadhaar,
        &["aadhaar", "aadhar", "uidai", "uid"],
    ),
    near(
        "national_id",
        "ID",
        r"[A-Z]{5}\d{4}[A-Z]",
        any,
        &["pan", "permanent account"],
    ),
    near(
        "national_id",
        "ID",
        r"\d{2} ?\d{3} ?\d{3} ?\d{3}",
        steuer_id,
        &["steuer", "tax", "idnr"],
    ),
    near("national_id", "ID", r"\d{11}", pesel, &["pesel"]),
    near(
        "national_id",
        "ID",
        r"\d{9}",
        bsn,
        &["bsn", "burgerservice"],
    ),
    near(
        "national_id",
        "ID",
        r"\d{3} ?\d{3} ?\d{3}",
        tfn,
        &["tfn", "tax file"],
    ),
    near(
        "passport",
        "PASSPORT",
        r"[A-Z]{0,3}\d[A-Z0-9]{5,8}",
        has_digit,
        &[
            "passport",
            "reisepass",
            "passeport",
            "pasaporte",
            "passaporto",
        ],
    ),
    near(
        "driver_license",
        "LICENSE",
        r"[A-Z0-9](?:[ -]?[A-Z0-9]){5,19}",
        has_digit,
        &[
            "driver's licen",
            "drivers licen",
            "driver licen",
            "driving licen",
            "license number",
            "licence number",
            "dl number",
            "driver’s licen",
        ],
    ),
    near(
        "bank_account",
        "ROUTING",
        r"\d{9}",
        routing,
        &["routing", "aba", "rtn"],
    ),
    near(
        "bank_account",
        "ACCOUNT",
        r"\d(?:[ -]?\d){6,16}",
        any,
        ACCOUNT,
    ),
    near(
        "date_of_birth",
        "BIRTHDATE",
        r"\d{1,4}[-/.]\d{1,2}[-/.]\d{1,4}",
        any,
        BIRTH,
    ),
    near(
        "date_of_birth",
        "BIRTHDATE",
        r"(?:\d{1,2}(?:st|nd|rd|th)?\.? )?(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]{0,6}\.? (?:\d{1,2}(?:st|nd|rd|th)?,? )?\d{4}",
        any,
        BIRTH,
    ),
    checked(
        "phone",
        "PHONE",
        r"\+\d{1,3}[ .-]?(?:\(\d{1,4}\)[ .-]?)?\d{1,4}(?:[ .-]?\d{2,4}){1,5}(?: ?(?:x|ext\.?) ?\d{1,6})?",
        phone,
    ),
    checked(
        "phone",
        "PHONE",
        r"(?:\+?1[ .-]?)?(?:\([2-9]\d{2}\) ?|[2-9]\d{2}[.-])[2-9]\d{2}[ .-]\d{4}(?: ?(?:x|ext\.?) ?\d{1,6})?",
        phone,
    ),
    checked("phone", "PHONE", r"\+[1-9]\d{8,14}", phone),
    near("phone", "PHONE", r"0[1-9]\d{8,10}", phone, PHONE),
    near(
        "phone",
        "PHONE",
        r"\(?\d{2,5}\)?(?:[ ./-]{0,2}\d{2,5}){1,5}(?: ?(?:x|ext\.?) ?\d{1,6})?",
        phone,
        PHONE,
    ),
    checked(
        "ip_address",
        "IP",
        r"\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}",
        ip,
    ),
    checked(
        "ip_address",
        "IP",
        r"[0-9A-Fa-f]{1,4}:(?:[0-9A-Fa-f]{0,4}:){2,6}[0-9A-Fa-f]{0,4}",
        ipv6,
    ),
    plain(
        "mac_address",
        "MAC",
        r"[0-9A-Fa-f]{2}(?:[:-][0-9A-Fa-f]{2}){5}",
    ),
    plain("crypto_wallet", "WALLET", r"0x[0-9a-fA-F]{40}"),
    checked(
        "crypto_wallet",
        "WALLET",
        r"bc1[02-9ac-hj-np-z]{25,60}",
        has_digit,
    ),
    near(
        "crypto_wallet",
        "WALLET",
        r"[13][1-9A-HJ-NP-Za-km-z]{25,34}",
        has_digit,
        &["bitcoin", "btc", "wallet", "address"],
    ),
    plain(
        "street_address",
        "ADDRESS",
        r"\d{1,6}[A-Za-z]? (?:[NSEW]\.? |North |South |East |West )?(?:[A-Z][A-Za-z'.-]{0,20} |\d{1,3}(?:st|nd|rd|th) ){1,4}(?:Street|Avenue|Boulevard|Road|Lane|Drive|Court|Square|Terrace|Highway|Parkway|Crescent|Turnpike|Causeway|Expressway|Way|Circle|Place|Trail|St|Ave|Blvd|Rd|Ln|Dr|Ct|Sq|Hwy|Pkwy|Ter)(?:\.?,? (?:Apt|Suite|Ste|Unit|Floor|#)\.? ?[A-Za-z0-9-]{1,6})?",
    ),
    near(
        "street_address",
        "ADDRESS",
        r"\d{1,6}[A-Za-z]?,? (?:[NSEW]\.? )?(?:[A-Z][A-Za-z'.-]{1,20} ){1,3}[A-Za-z][A-Za-z'.-]{1,20}(?:,? (?:Apt|Suite|Ste|Unit|Floor|#)\.? ?[A-Za-z0-9-]{1,6})?",
        no_date,
        LIVES,
    ),
];

/// Kinds that are only hidden when someone asks for them, because they're rarely personal.
pub const ON_REQUEST: &[&str] = &["ip_address", "mac_address"];

/// How many bits of surprise each letter holds.
fn entropy(text: &str) -> f64 {
    let mut counts = [0_u32; 256];
    for byte in text.bytes() {
        counts[usize::from(byte)] += 1;
    }
    let all = text.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let share = f64::from(*count) / all;
            -share * share.log2()
        })
        .sum()
}

fn random(text: &str) -> bool {
    has_digit(text) && text.bytes().any(|byte| byte.is_ascii_alphabetic()) && entropy(text) > 3.0
}

/// Whether what's behind `password =` looks like a value, and not like code or a stand-in.
fn assigned(text: &str) -> bool {
    let value = text[value_of(text)..].trim_matches(['"', '\'', '`']);
    let low = value.to_ascii_lowercase();
    let stand_in = [
        "your",
        "example",
        "xxxx",
        "****",
        "....",
        "changeme",
        "placeholder",
        "redacted",
        "<",
        "${",
        "{{",
        "$(",
        "process.env",
        "os.environ",
        "os.getenv",
        "getenv",
        "env.",
        "none",
        "null",
        "undefined",
        "true",
        "false",
        "string",
        "required",
        "optional",
        "todo",
        "secrets.",
    ];
    value.len() >= 6
        && !stand_in
            .iter()
            .any(|word| low.starts_with(word) || low == *word)
        && !value.contains(['(', ')', '[', ']', '{', '}'])
        // As in `token_url`. A password within an address has a pattern of its own.
        && !value.contains("://")
        && {
            let kinds = [
                value.bytes().any(|byte| byte.is_ascii_lowercase()),
                value.bytes().any(|byte| byte.is_ascii_uppercase()),
                has_digit(value),
                value
                    .bytes()
                    .any(|byte| byte.is_ascii_punctuation() && !b"_-.".contains(&byte)),
            ];
            let kinds = kinds.iter().filter(|kind| **kind).count();
            kinds >= 3 || (kinds == 2 && has_digit(value) && entropy(value) > 2.5)
        }
}

/// The value in `name = "value"`.
fn value_of(text: &str) -> usize {
    let sign = text.find(['=', ':']).unwrap_or(0);
    let rest = &text[sign..];
    sign + rest
        .find(|letter: char| !matches!(letter, '=' | ':' | '>' | ' ' | '"' | '\'' | '`'))
        .unwrap_or(0)
}

fn after_colon(text: &str) -> usize {
    // scheme://user:password@host
    let user = text.find("://").map_or(0, |at| at + 3);
    text[user..].find(':').map_or(0, |at| user + at + 1)
}

fn after_space(text: &str) -> usize {
    text.rfind(' ').map_or(0, |at| at + 1)
}

fn url_password(text: &str) -> bool {
    let password = text[after_colon(text)..].trim_end_matches('@');
    !matches!(
        password,
        "password" | "pass" | "pwd" | "xxx" | "****" | "..."
    ) && !password.starts_with(['$', '<', '{'])
}

fn random_after_space(text: &str) -> bool {
    random(&text[after_space(text)..])
}

const fn valued(
    kind: &'static str,
    tag: &'static str,
    regex: &'static str,
    check: fn(&str) -> bool,
    value: fn(&str) -> usize,
) -> Pattern {
    Pattern {
        check,
        value,
        ..plain(kind, tag, regex)
    }
}

/// Keys, tokens and passwords, by who gives them out.
pub const SECRETS: &[Pattern] = &[
    Pattern {
        apart: false,
        ..plain(
            "private_key",
            "PRIVATE_KEY",
            r"-----BEGIN (?:[A-Z0-9]{1,20} ){0,3}PRIVATE KEY(?: BLOCK)?-----[A-Za-z0-9+/=\s\\:,]*(?:-{1,2}[A-Za-z0-9+/=\s\\:,]+)*(?:-----END [A-Z0-9 ]{1,60}-----)?",
        )
    },
    checked(
        "aws_key",
        "AWS_KEY",
        r"(?:AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}",
        any,
    ),
    valued(
        "aws_key",
        "AWS_SECRET",
        r#"(?i:aws_?(?:secret)?_?(?:access)?_?key(?:_?id)?|secret_?access_?key)["'`]? ?(?:=|:|=>|:=) ?["'`]?[A-Za-z0-9/+]{40}"#,
        any,
        value_of,
    ),
    plain(
        "github_token",
        "GITHUB_TOKEN",
        r"gh[pousr]_[A-Za-z0-9]{36,}",
    ),
    plain(
        "github_token",
        "GITHUB_TOKEN",
        r"github_pat_[A-Za-z0-9_]{60,}",
    ),
    plain(
        "gitlab_token",
        "GITLAB_TOKEN",
        r"gl(?:pat|dt|rt|cbt|ptt|ft|soat|agent|oas)-[A-Za-z0-9_.-]{20,}",
    ),
    plain(
        "slack_token",
        "SLACK_TOKEN",
        r"xox[abeoprs]-[A-Za-z0-9-]{10,}",
    ),
    plain(
        "slack_token",
        "SLACK_TOKEN",
        r"xapp-\d-[A-Z0-9]+-\d+-[a-f0-9]{30,80}",
    ),
    plain(
        "webhook",
        "WEBHOOK",
        r"https://hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9/_+-]{20,}",
    ),
    plain(
        "webhook",
        "WEBHOOK",
        r"https://(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/\d{17,20}/[A-Za-z0-9_-]{60,80}",
    ),
    plain(
        "anthropic_key",
        "ANTHROPIC_KEY",
        r"sk-ant-[A-Za-z0-9]{3,10}-[A-Za-z0-9_-]{20,}",
    ),
    plain(
        "openai_key",
        "OPENAI_KEY",
        r"sk-(?:proj|svcacct|admin|None)-[A-Za-z0-9_-]{20,}",
    ),
    plain(
        "openrouter_key",
        "OPENROUTER_KEY",
        r"sk-or-(?:v1-)?[a-f0-9]{40,80}",
    ),
    checked("openai_key", "API_KEY", r"sk-[A-Za-z0-9]{16,64}", random),
    plain("relayorb_key", "RELAYORB_KEY", r"rk-[a-f0-9]{64}"),
    plain("google_key", "GOOGLE_KEY", r"AIza[A-Za-z0-9_-]{35}"),
    plain("google_key", "GOOGLE_TOKEN", r"ya29\.[A-Za-z0-9_-]{20,}"),
    plain("google_key", "GOOGLE_SECRET", r"GOCSPX-[A-Za-z0-9_-]{28}"),
    plain(
        "stripe_key",
        "STRIPE_KEY",
        r"(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{16,}",
    ),
    plain(
        "stripe_key",
        "STRIPE_SECRET",
        r"whsec_[A-Za-z0-9+/=]{24,80}",
    ),
    plain("huggingface_token", "HF_TOKEN", r"hf_[A-Za-z0-9]{30,50}"),
    plain("groq_key", "GROQ_KEY", r"gsk_[A-Za-z0-9]{40,64}"),
    plain("xai_key", "XAI_KEY", r"xai-[A-Za-z0-9]{70,90}"),
    plain("npm_token", "NPM_TOKEN", r"npm_[A-Za-z0-9]{36}"),
    plain("pypi_token", "PYPI_TOKEN", r"pypi-[A-Za-z0-9_-]{50,}"),
    plain(
        "sendgrid_key",
        "SENDGRID_KEY",
        r"SG\.[A-Za-z0-9_-]{16,32}\.[A-Za-z0-9_-]{32,64}",
    ),
    plain("mailgun_key", "MAILGUN_KEY", r"key-[a-f0-9]{32}"),
    plain("twilio_key", "TWILIO_KEY", r"(?:SK|AC)[a-f0-9]{32}"),
    plain(
        "digitalocean_token",
        "DIGITALOCEAN_TOKEN",
        r"do[opr]_v1_[a-f0-9]{64}",
    ),
    plain(
        "databricks_token",
        "DATABRICKS_TOKEN",
        r"dapi[a-f0-9]{32}(?:-\d)?",
    ),
    plain(
        "shopify_token",
        "SHOPIFY_TOKEN",
        r"shp(?:at|ca|pa|ss)_[a-fA-F0-9]{32}",
    ),
    plain(
        "square_token",
        "SQUARE_TOKEN",
        r"(?:EAAA|sq0(?:atp|csp|idp)-)[A-Za-z0-9_-]{22,64}",
    ),
    plain(
        "telegram_token",
        "TELEGRAM_TOKEN",
        r"\d{8,10}:AA[A-Za-z0-9_-]{33}",
    ),
    plain(
        "discord_token",
        "DISCORD_TOKEN",
        r"[MNO][A-Za-z0-9_-]{23,27}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,40}",
    ),
    plain(
        "atlassian_token",
        "ATLASSIAN_TOKEN",
        r"ATATT3[A-Za-z0-9_=-]{50,}",
    ),
    plain(
        "linear_key",
        "LINEAR_KEY",
        r"lin_(?:api|oauth)_[A-Za-z0-9]{32,64}",
    ),
    plain(
        "notion_token",
        "NOTION_TOKEN",
        r"(?:ntn_|secret_)[A-Za-z0-9]{40,60}",
    ),
    plain("vault_token", "VAULT_TOKEN", r"hv[bsr]\.[A-Za-z0-9_-]{24,}"),
    plain(
        "terraform_token",
        "TERRAFORM_TOKEN",
        r"[A-Za-z0-9]{14}\.atlasv1\.[A-Za-z0-9_=-]{60,70}",
    ),
    plain(
        "grafana_token",
        "GRAFANA_TOKEN",
        r"glsa_[A-Za-z0-9]{32}_[a-fA-F0-9]{8}",
    ),
    plain(
        "sentry_token",
        "SENTRY_TOKEN",
        r"sntry[su]_[A-Za-z0-9+/=_-]{40,}",
    ),
    plain(
        "planetscale_token",
        "PLANETSCALE_TOKEN",
        r"pscale_(?:tkn|pw|oauth)_[A-Za-z0-9_.=-]{32,64}",
    ),
    plain(
        "azure_key",
        "AZURE_KEY",
        r"(?i:AccountKey|SharedAccessKey)=[A-Za-z0-9+/]{40,}={0,2}",
    ),
    plain(
        "jwt",
        "JWT",
        r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{10,}",
    ),
    Pattern {
        apart: false,
        ..valued(
            "password",
            "PASSWORD",
            r"[a-z][a-z0-9+.-]{1,20}://[^\s/:@'\x22<>]{0,60}:[^\s/@'\x22<>]{3,}@",
            url_password,
            after_colon,
        )
    },
    valued(
        "password",
        "TOKEN",
        r"(?i:authorization: ?|-H ['\x22]?authorization: ?)?(?i:bearer|basic) [A-Za-z0-9_.+/=-]{16,}",
        random_after_space,
        after_space,
    ),
    valued(
        "password",
        "PASSWORD",
        r#"(?i:[A-Za-z0-9_.-]{0,30}(?:pass(?:word|wd|phrase|code)?|pwd|secret|token|api[_-]?key|access[_-]?key|auth[_-]?key|private[_-]?key|client[_-]?secret|credentials?)[A-Za-z0-9_]{0,20})["'`]? {0,2}(?:=>|:=|==|=|:) {0,2}(?:"[^\s"]{6,200}|'[^\s']{6,200}|["'`]?[^\s"'`,;<>&]{6,})"#,
        assigned,
        value_of,
    ),
    near(
        "password",
        "KEY",
        r"[A-Za-z0-9][A-Za-z0-9_.-]{15,99}",
        key_shaped,
        KEY,
    ),
    near(
        "password",
        "PASSWORD",
        r"[^\s,;<>|]{8,64}",
        strong_password,
        &[
            "password",
            "passwords",
            "passwort",
            "passcode",
            "passphrase",
            "pre-shared key",
            "mot de passe",
            "contraseña",
        ],
    ),
    near(
        "password",
        "PASSWORD",
        r"[^\s,;<>()]{8,64}",
        spoken_password,
        &[
            "password is ",
            "passwort ist ",
            "passcode is ",
            "password: ",
            "pwd is ",
        ],
    ),
];

/// A long random text next to the words "API key". The names of models and versions look a little
/// like keys, but none of their parts is long.
fn key_shaped(text: &str) -> bool {
    let parts: Vec<&str> = text.split(['-', '_', '.']).collect();
    if [".com", ".net", ".org", ".io", ".dev"]
        .iter()
        .any(|end| text.contains(end))
    {
        return false;
    }
    let uuid = parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12]);
    uuid || parts.iter().any(|part| part.len() >= 16 && random(part))
}

/// What people make up when a form asks for letters, digits and signs, near the word "password".
fn strong_password(text: &str) -> bool {
    let text = text.trim_matches(['"', '\'', '`', '*', '.', ':']);
    let signs = text
        .bytes()
        .filter(|byte| b"!@#$%^&*+?~".contains(byte))
        .count();
    let kinds = [
        text.bytes().any(|byte| byte.is_ascii_lowercase()),
        text.bytes().any(|byte| byte.is_ascii_uppercase()),
        has_digit(text),
        signs > 0,
    ];
    // Code and addresses have signs too.
    let code = ["://", "()", "&&", "->", "${", "{{", "!=", "=="];
    text.len() >= 8
        && kinds.iter().filter(|kind| **kind).count() >= 3
        && has_digit(text)
        && !code.iter().any(|part| text.contains(part))
        && (signs > 0 || !text.contains(['(', '[', '{', '/', '=', '_', '-', '.']))
}

/// A password in a sentence, such as "my password is hunter2!".
fn spoken_password(text: &str) -> bool {
    let kinds = [
        text.bytes().any(|byte| byte.is_ascii_lowercase()),
        text.bytes().any(|byte| byte.is_ascii_uppercase()),
        has_digit(text),
        text.trim_end_matches(['.', '!', '?', ':'])
            .bytes()
            .any(|byte| byte.is_ascii_punctuation()),
    ];
    kinds.iter().filter(|kind| **kind).count() >= 2 && has_digit(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_checked_the_way_their_issuers_do() {
        assert!(
            card("4111 1111 1111 1111") && card("378282246310005") && !card("4111111111111112")
        );
        assert!(iban("DE89 3704 0044 0532 0130 00") && !iban("DE89 3704 0044 0532 0130 01"));
        assert!(iban("GB82 WEST 1234 5698 7654 32") && iban("FR1420041010050500013M02606"));
        assert!(nhs("943 476 5919") && !nhs("943 476 5918"));
        assert!(sin("046 454 286") && !sin("046 454 287"));
        assert!(cpf("111.444.777-35") && !cpf("111.444.777-36"));
        assert!(dni("12345678Z") && dni("X1234567L") && !dni("12345678A"));
        assert!(codice("RSSMRA85T10A562S") && !codice("RSSMRA85T10A562T"));
        assert!(aadhaar("2363 5814 0002") == aadhaar("236358140002"));
        assert!(steuer_id("86095742719") && !steuer_id("86095742718"));
        assert!(pesel("44051401359") && !pesel("44051401358"));
        assert!(bsn("111222333") && !bsn("111222334"));
        assert!(tfn("123456782") && !tfn("123456789"));
        assert!(routing("021000021") && !routing("021000022"));
        assert!(nir("1 84 12 76 451 089 46") && !nir("1 84 12 76 451 089 47"));
        assert!(ssn("536-90-4399") && !ssn("000-12-3456") && !ssn("666-12-3456"));
    }
}
