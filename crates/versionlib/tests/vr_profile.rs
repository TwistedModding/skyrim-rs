// Copyright (c) 2026 TwistedModding. SPDX-License-Identifier: MPL-2.0-no-copyleft-exception
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// This Source Code Form is "Incompatible With Secondary Licenses", as defined by the Mozilla Public License, v. 2.0.
//! The shipped Skyrim VR profile against the real VR Address Library and the manifests of built DLLs.
//!
//! `VERSIONLIB_DIR` names a folder holding `version-1-4-15-0.csv`; `VR_CHECK_DLLS` lists DLLs,
//! separated by `;`, whose manifests are checked. Without them the profile is only parsed.

use std::path::PathBuf;

use versionlib::VersionDb;
use versionlib::manifest::{self, Fit};
use versionlib::profile;

fn shipped() -> profile::Profile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../host/profiles/1-4-15.profile");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let start = std::time::Instant::now();
    let p = profile::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    eprintln!("parsed {} bytes in {:?}", text.len(), start.elapsed());
    p
}

#[test]
fn vr_profile_parses_and_names_its_file() {
    let p = shipped();
    assert_eq!(p.name(), "1.4.15");
    assert_eq!(p.address_library(), "version-1-4-15-0.csv");
    assert!(p.se_database());
}

#[test]
fn vr_profile_fits_the_listed_dlls() {
    let (Some(dir), Some(dlls)) = (std::env::var_os("VERSIONLIB_DIR"), std::env::var("VR_CHECK_DLLS").ok()) else {
        eprintln!("skipped: VERSIONLIB_DIR and VR_CHECK_DLLS not set");
        return;
    };
    let p = shipped();
    let db = VersionDb::open(&PathBuf::from(dir).join("version-1-4-15-0.csv")).unwrap();
    let mut all_fit = true;
    for dll in dlls.split(';').filter(|d| !d.is_empty()) {
        let pe = std::fs::read(dll).unwrap_or_else(|e| panic!("{dll}: {e}"));
        let fit = manifest::fit(&pe, &p, Some(&db));
        match &fit {
            Fit::Lacks(lacks) => {
                all_fit = false;
                eprintln!("{dll}: lacks {}", lacks.len());
                for (record, why) in lacks {
                    eprintln!("  {why:?} {record}");
                }
            }
            other => eprintln!("{dll}: {other:?}"),
        }
    }
    if std::env::var_os("VR_CHECK_STRICT").is_some() {
        assert!(all_fit, "a listed DLL does not fit the VR profile");
    }
}

/// The DLLs in `VR_CHECK_DLLS` against every other shipped profile's rows (the Address Library
/// files of SE and AE are not needed for that): a member read through the profile for VR's sake
/// must stay usable on SE and AE.
#[test]
fn other_profiles_still_fit_the_listed_dlls() {
    let Ok(dlls) = std::env::var("VR_CHECK_DLLS") else {
        eprintln!("skipped: VR_CHECK_DLLS not set");
        return;
    };
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../host/profiles");
    let mut lacking_any = false;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == "1-4-15.profile") || path.extension().is_none_or(|e| e != "profile") {
            continue;
        }
        let p = profile::parse(&std::fs::read_to_string(&path).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for dll in dlls.split(';').filter(|d| !d.is_empty()) {
            let records = manifest::read(&std::fs::read(dll).unwrap()).unwrap();
            let lacks = manifest::lacking(&records, &p);
            let name = path.file_name().unwrap().to_string_lossy();
            if lacks.is_empty() {
                eprintln!("{name}: {dll}: fits");
            } else {
                lacking_any = true;
                eprintln!("{name}: {dll}: lacks {}", lacks.len());
                for (record, why) in lacks {
                    eprintln!("  {why:?} {record}");
                }
            }
        }
    }
    if std::env::var_os("VR_CHECK_STRICT").is_some() {
        assert!(!lacking_any, "a listed DLL does not fit a shipped profile");
    }
}
