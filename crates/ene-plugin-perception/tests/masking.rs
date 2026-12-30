//! Privacy masking: built-in secret shapes, user regexes and blocked apps.

use ene_plugin_perception::PrivacyMask;

#[test]
fn bearer_tokens_and_api_keys_are_redacted() {
    let mask = PrivacyMask::default();
    let text = "Authorization: Bearer abc.def-123 and key sk-abcdefgh1234 here";
    let masked = mask.mask_text(text).expect("something was redacted");
    assert!(!masked.contains("abc.def-123"), "{masked}");
    assert!(!masked.contains("sk-abcdefgh1234"), "{masked}");
    assert!(masked.contains("[REDACTED]"), "{masked}");
}

#[test]
fn github_and_aws_key_shapes_are_redacted() {
    let mask = PrivacyMask::default();
    let text = "ghp_abcdefghijklmnopqrst and AKIAIOSFODNN7EXAMPLE leaked";
    let masked = mask.mask_text(text).expect("something was redacted");
    assert!(!masked.contains("ghp_abcdefghijklmnopqrst"), "{masked}");
    assert!(!masked.contains("AKIAIOSFODNN7EXAMPLE"), "{masked}");
}

#[test]
fn key_value_secrets_keep_the_key_name() {
    let mask = PrivacyMask::default();
    let text = "password=hunter2 secret: s3cr3t token=tok-1 api_key=abcd";
    let masked = mask.mask_text(text).expect("something was redacted");
    assert!(!masked.contains("hunter2"), "{masked}");
    assert!(!masked.contains("s3cr3t"), "{masked}");
    assert!(!masked.contains("tok-1"), "{masked}");
    assert!(!masked.contains("abcd"), "{masked}");
    assert!(masked.contains("password="), "{masked}");
    assert!(masked.contains("token="), "{masked}");
}

#[test]
fn japanese_adjacent_key_value_secrets_are_redacted() {
    let mask = PrivacyMask::default();

    // A Japanese character before the key is still a boundary: in Rust's
    // `regex` it is a word character, so `\b` alone would never match here.
    let masked = mask
        .mask_text("パスワードにpassword=hunter2")
        .expect("the assignment is redacted");
    assert_eq!(masked, "パスワードにpassword=[REDACTED]", "{masked}");

    // An ASCII word continues into `password`, so it is not a key of its own.
    assert_eq!(mask.mask_text("mypassword=notmatched"), None);

    // A plain assignment at the start of the text is redacted as well.
    let masked = mask.mask_text("token=abc123").expect("redacted");
    assert_eq!(masked, "token=[REDACTED]", "{masked}");
}

#[test]
fn credit_card_like_digit_runs_are_redacted() {
    let mask = PrivacyMask::default();
    let spaced = mask.mask_text("card 4111 1111 1111 1111 was charged");
    let plain = mask.mask_text("card 4111111111111111 was charged");
    for masked in [spaced, plain] {
        let masked = masked.expect("something was redacted");
        assert!(!masked.contains("4111"), "{masked}");
        assert!(masked.contains("[REDACTED]"), "{masked}");
    }
}

#[test]
fn clean_text_is_left_alone() {
    let mask = PrivacyMask::default();
    assert_eq!(mask.mask_text("hello world, nothing secret"), None);
}

#[test]
fn user_patterns_add_to_the_built_in_rules() {
    let mask = PrivacyMask::new(&["secret-\\d+".to_owned()], &[]);
    let masked = mask
        .mask_text("my secret-123 and sk-abcdefgh1234")
        .expect("something was redacted");
    assert!(!masked.contains("secret-123"), "{masked}");
    assert!(!masked.contains("sk-abcdefgh1234"), "{masked}");
}

#[test]
fn an_invalid_user_regex_is_skipped_not_fatal() {
    let mask = PrivacyMask::new(&["(".to_owned(), "([".to_owned()], &[]);
    assert_eq!(mask.mask_text("hello world"), None);
    let masked = mask
        .mask_text("still sk-abcdefgh1234 redacted")
        .expect("the built-in rules still run");
    assert!(!masked.contains("sk-abcdefgh1234"), "{masked}");
}

#[test]
fn a_blocked_app_is_compared_against_the_app_metadata_exactly() {
    let mask = PrivacyMask::new(&[], &["chrome".to_owned()]);
    // Trimmed, case-insensitive and with or without `.exe`.
    for app in ["Chrome", "CHROME", " chrome ", "chrome.exe", "Chrome.EXE"] {
        assert!(mask.is_blocked_app(Some(app), ""), "{app} is the app");
    }
    // No substring: a longer or a shorter name is another app.
    for app in ["google chrome", "chromebook", "chrom", ""] {
        assert!(!mask.is_blocked_app(Some(app), "unrelated text"), "{app}");
    }
    assert!(!mask.is_blocked_app(Some("Terminal"), "unrelated text"));
}

#[test]
fn a_blocked_app_is_a_whole_word_of_a_text_without_one() {
    let mask = PrivacyMask::new(&[], &["LINE".to_owned()]);
    // A name next to Japanese characters is still that name, and so is one
    // between spaces or alone.
    for text in ["LINEを開いた", "in LINE today", "LINE", "「LINE」"] {
        assert!(mask.is_blocked_app(None, text), "{text}");
    }
    // A longer word is not the name.
    for text in ["the deadline is close", "online shopping", "outline it"] {
        assert!(!mask.is_blocked_app(None, text), "{text}");
    }
}

#[test]
fn an_app_metadata_stops_the_text_from_being_searched() {
    let mask = PrivacyMask::new(&[], &["chrome".to_owned()]);
    assert!(
        !mask.is_blocked_app(Some("Terminal"), "chrome is mentioned here"),
        "the front window is the whole answer"
    );
    assert!(
        mask.is_blocked_app(None, "chrome is mentioned here"),
        "without one, the text is searched"
    );
}

#[test]
fn no_blocked_apps_means_nothing_is_blocked() {
    let mask = PrivacyMask::default();
    assert!(!mask.is_blocked_app(Some("chrome"), "chrome"));
}

#[test]
fn blank_blocked_app_names_are_ignored() {
    let mask = PrivacyMask::new(&[], &["  ".to_owned()]);
    assert!(!mask.is_blocked_app(Some("anything"), "anything"));
}
