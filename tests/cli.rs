//! Run the real `uddhar` binary on an image file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn uddhar(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_uddhar")).args(args).output().expect("run uddhar")
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn photo(seed: u8) -> Vec<u8> {
    let pixels: Vec<u8> = (0..96 * 64 * 3).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect();
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85).encode(&pixels, 96, 64, jpeg_encoder::ColorType::Rgb).unwrap();
    out
}

/// A small "card" image with three photos at cluster boundaries.
fn make_card(dir: &Path) -> (PathBuf, Vec<Vec<u8>>) {
    let photos: Vec<Vec<u8>> = (1..=3).map(photo).collect();
    let mut card = vec![0x11u8; 64 * 1024];
    for p in &photos {
        card.extend_from_slice(p);
        card.resize(card.len().div_ceil(32 * 1024) * 32 * 1024 + 32 * 1024, 0x22);
    }
    card.resize(1 << 20, 0);
    let path = dir.join("card.img");
    fs::write(&path, &card).unwrap();
    (path, photos)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("uddhar-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn rescue_images_a_source_and_recovers_its_photos() {
    let dir = temp_dir("rescue");
    let (card, photos) = make_card(&dir);
    let out = dir.join("out");
    let run = uddhar(&["rescue", card.to_str().unwrap(), out.to_str().unwrap()]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("Every sector was read."), "{}", text(&run));
    assert!(text(&run).contains("Recovered 3 files"), "{}", text(&run));

    assert_eq!(fs::read(out.join("card.img")).unwrap(), fs::read(&card).unwrap());
    let map = fs::read_to_string(out.join("card.map")).unwrap();
    assert!(map.contains("# Mapfile. Created by uddhar"));
    assert!(map.lines().any(|l| l.trim_end().ends_with('+') && l.contains("0x00100000")), "{map}");

    let mut recovered: Vec<Vec<u8>> = fs::read_dir(out.join("recovered").join("jpg"))
        .unwrap()
        .map(|e| fs::read(e.unwrap().path()).unwrap())
        .collect();
    recovered.sort();
    let mut expected = photos.clone();
    expected.sort();
    assert_eq!(recovered, expected);
    let report = fs::read_to_string(out.join("recovered").join("report.csv")).unwrap();
    assert_eq!(report.lines().count(), 4);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_finished_rescue_run_again_continues_from_its_map() {
    let dir = temp_dir("resume");
    let (card, _) = make_card(&dir);
    let image = dir.join("copy.img");
    let first = uddhar(&["image", card.to_str().unwrap(), image.to_str().unwrap()]);
    assert!(first.status.success(), "{}", text(&first));
    let again = uddhar(&["image", card.to_str().unwrap(), image.to_str().unwrap()]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(text(&again).contains("Continuing from"), "{}", text(&again));
    assert_eq!(fs::read(&image).unwrap(), fs::read(&card).unwrap());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_existing_image_without_its_map_is_not_overwritten() {
    let dir = temp_dir("refuse");
    let (card, _) = make_card(&dir);
    let image = dir.join("old.img");
    fs::write(&image, b"something precious").unwrap();
    let run = uddhar(&["image", card.to_str().unwrap(), image.to_str().unwrap()]);
    assert!(!run.status.success());
    assert!(text(&run).contains("exists but its map"), "{}", text(&run));
    assert_eq!(fs::read(&image).unwrap(), b"something precious");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn carve_without_a_map_still_recovers_files() {
    let dir = temp_dir("carve");
    let (card, _) = make_card(&dir);
    let out = dir.join("found");
    let run = uddhar(&["carve", card.to_str().unwrap(), out.to_str().unwrap()]);
    assert!(run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("Recovered 3 files"), "{}", text(&run));
    fs::remove_dir_all(&dir).unwrap();
}
