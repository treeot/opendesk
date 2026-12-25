use super::*;
use crate::{
    company::{mock::{sync_reply, temp_dir, SELF}, parse_sync, CompanyMarker},
    unattended::{self, Lookup},
    windows_service::{build_setup, NewSecrets},
};

const VERSION: &str = "0.1.0-beta.15";
const PASSWORD: &str = "tulip-orbit-canyon";

fn flip(bytes: &[u8]) -> Option<Vec<u8>> { Some(bytes.iter().map(|byte| byte ^ 0x5a).collect()) }

fn config() -> Config {
    Config::default().with(|config| {
        config.id = SELF.into();
        config.unattended_enabled = true;
        config.unattended_password_set = true;
        config.recent_ids = vec!["999999999".into()];
    })
}

/// A joined and synced company, as the app holds it.
fn company(dir: &Path) -> serde_json::Value {
    let mut store = CompanyStore::load(dir, None);
    store.join("https://console.example.com".into(), "Acme");
    let Ok(update) = parse_sync(sync_reply(|reply| reply["policy"]["allow_files"] = false.into()).as_bytes(), SELF, 1_000) else { panic!("a good answer") };
    store.apply(update);
    store.saved().unwrap()
}

fn managed(config: &Config) -> Config {
    config.with(|config| config.company = Some(CompanyMarker { console_url: "https://console.example.com".into(), org_name: "Acme".into() }))
}

fn user_store(dir: &Path) -> MachineStore {
    let store = MachineStore::new(dir.join("user-secrets"), flip, flip);
    unattended::save_password(&store, PASSWORD).unwrap();
    unattended::save_company_token(&store, "device-token").unwrap();
    store
}

fn setup(dir: &Path) -> Setup { build_setup(&user_store(dir), VERSION, &managed(&config()), Some(company(dir)), NewSecrets::default()).unwrap() }

#[test]
fn a_setup_has_the_users_identity_and_only_what_the_service_needs() {
    let dir = temp_dir("service-build");
    let setup = setup(&dir);
    assert_eq!(setup.config.id, SELF);
    assert!(setup.config.recent_ids.is_empty() && setup.config.company_passwords.is_empty());
    assert_eq!((setup.password.as_str(), setup.company.unwrap().token.as_str()), (PASSWORD, "device-token"));
    // Secrets about to be saved win over the saved ones.
    let twofa = config().with(|config| config.unattended_twofa_enabled = true);
    let new = NewSecrets { password: Some("another-long-password".into()), totp: Some("SECRET".into()) };
    let setup = build_setup(&user_store(&dir), VERSION, &twofa, None, new).unwrap();
    assert_eq!((setup.password.as_str(), setup.totp_secret.as_deref()), ("another-long-password", Some("SECRET")));
    // Nothing to host with: no service.
    let off = config().with(|config| config.unattended_enabled = false);
    assert!(build_setup(&user_store(&dir), VERSION, &off, None, NewSecrets::default()).is_err());
    assert!(build_setup(&user_store(&dir), VERSION, &twofa, None, NewSecrets::default()).err().unwrap().contains("2FA"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_helper_only_takes_the_file_that_was_approved() {
    let dir = temp_dir("service-file");
    let order = Order::Setup(Box::new(setup(&dir)));
    let (file, proof) = pack(&order, None, flip).unwrap();
    assert!(!String::from_utf8_lossy(&file).contains(PASSWORD));
    assert!(matches!(unpack(&file, &proof, flip), Some(Order::Setup(_))));
    // Another well-formed file, put there after the prompt.
    let (other, _) = pack(&Order::Remove, None, flip).unwrap();
    assert!(unpack(&other, &proof, flip).is_none());

    let key = [7; 32];
    let (file, proof) = pack(&order, Some(&key), flip).unwrap();
    assert!(matches!(unpack(&file, &proof, flip), Some(Order::Setup(_))));
    let (forged, _) = pack(&Order::Remove, Some(&[8; 32]), flip).unwrap();
    assert!(unpack(&forged, &proof, flip).is_none());
    for changed in [0, 31, 32, file.len() - 1] {
        let mut file = file.clone();
        file[changed] ^= 1;
        assert!(unpack(&file, &proof, flip).is_none());
    }
    assert!(unpack(&file[..10], &proof, flip).is_none() && unpack(&[], &proof, flip).is_none());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn hmac_matches_rfc_4231() {
    // Case 2 has a short key; shorter keys are padded with zeros.
    let mut key = [0; 32];
    key[..4].copy_from_slice(b"Jefe");
    assert_eq!(hex(&hmac(&key, b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
}

#[test]
fn the_helper_refuses_settings_that_would_not_run_safely() {
    let dir = temp_dir("service-check");
    let good = setup(&dir);
    assert_eq!(good.check(), Ok(()));
    let bad: [fn(&mut Setup); 10] = [
        |setup| setup.setup_id = "x --other".into(),
        |setup| setup.config.id = "12".into(),
        |setup| setup.config.registration_token = String::new(),
        |setup| setup.config.relay_urls = vec!["ws://relay.example.com/ws".into()],
        |setup| setup.password = String::new(),
        |setup| setup.config.unattended_enabled = false,
        |setup| setup.config.unattended_twofa_enabled = true,
        // A managed device without its company's settings would be a way out.
        |setup| setup.company = None,
        |setup| setup.company.as_mut().unwrap().settings["synced"]["policy"]["viewers"] = "everybody".into(),
        |setup| setup.app_version = "1 --other".into(),
    ];
    for (index, change) in bad.into_iter().enumerate() {
        let mut setup = good.clone();
        change(&mut setup);
        assert!(setup.check().is_err(), "{index}");
        let (file, proof) = pack(&Order::Setup(Box::new(setup)), None, flip).unwrap();
        assert!(unpack(&file, &proof, flip).is_none(), "{index}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_service_starts_with_what_the_helper_wrote() {
    let dir = temp_dir("service-state");
    let folder = dir.join("machine");
    fs::create_dir_all(&folder).unwrap();
    let setup = setup(&dir);
    write_state(&folder, &setup, flip, flip).unwrap();

    let config = crate::config::ConfigStore::load_for_service(&folder, None).unwrap().config;
    assert_eq!((config.id.as_str(), &config.registration_token), (SELF, &setup.config.registration_token));
    let store = MachineStore::new(folder.join(SECRETS_FILE), flip, flip);
    let check = unattended::check(&store, config.unattended_enabled, config.unattended_password_set, config.unattended_twofa_enabled);
    assert_eq!(check.password.as_deref(), Some(PASSWORD));
    assert_eq!(unattended::read_company_token(&store), Lookup::Found("device-token".into()));
    let company = CompanyStore::load(&folder, config.company.as_ref());
    assert!(company.joined() && !company.locked() && !company.allows("files"));

    // Events not yet sent stay with the same membership, and only with it.
    let queue = folder.join("company-audit.jsonl");
    fs::write(&queue, b"{\"next_seq\":5}\n").unwrap();
    write_state(&folder, &setup, flip, flip).unwrap();
    assert!(queue.exists());
    let mut rejoined = setup.clone();
    rejoined.company.as_mut().unwrap().token = "another-token".into();
    write_state(&folder, &rejoined, flip, flip).unwrap();
    assert!(!queue.exists());

    // Without its company.json the service is locked, not free.
    fs::remove_file(folder.join("company.json")).unwrap();
    assert!(CompanyStore::load(&folder, config.company.as_ref()).locked());

    // Leaving takes all of it away, and removing the service the rest.
    let owned = self::config();
    let own = build_setup(&user_store(&dir), VERSION, &owned, None, NewSecrets::default()).unwrap();
    write_state(&folder, &own, flip, flip).unwrap();
    assert!(!folder.join("company.json").exists());
    assert_eq!(unattended::read_company_token(&store), Lookup::Missing);
    fs::create_dir(folder.join("recordings")).unwrap();
    clear_state(&folder).unwrap();
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1, "recordings are kept");
    assert!(crate::config::ConfigStore::load_for_service(&folder, None).is_err());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn helper_command_lines_round_trip() {
    let parse = |line: &str| {
        // As Windows splits it: quotes only around the file.
        let args: Vec<OsString> = line.split('"').enumerate().flat_map(|(index, part)| if index % 2 == 1 { vec![part.into()] } else { part.split_whitespace().map(OsString::from).collect() }).collect();
        helper_task(&args)
    };
    let file = PathBuf::from(r"C:\Users\A B\Temp\x.bin");
    for task in [
        HelperTask::Apply { file: file.clone(), proof: Proof::Digest([0xab; 32]) },
        HelperTask::Join { file: file.clone(), proof: Proof::Key([1; 32]), app: 77, ready: 1234 },
        HelperTask::Owned,
        HelperTask::Remove,
        HelperTask::Uninstall,
    ] {
        assert_eq!(parse(&task.arguments()), Some(Ok(task)));
    }
    assert_eq!(parse("--background"), None);
    let digest = "ab".repeat(32);
    for bad in ["", "apply", "remove x", &format!("apply \\\\server\\x {digest}"), &format!("apply x.bin {digest}"), "apply C:\\x abcd", &format!("join C:\\x {digest} 7 me")] {
        assert_eq!(parse(&format!("{HELPER_ARG} {bad}")), Some(Err(())), "{bad}");
    }
    assert_eq!(helper_outcome(0), Ok(()));
    assert!(helper_outcome(30).unwrap_err().contains("nothing was changed"));
    assert!(helper_outcome(25).unwrap_err().contains("Restart Windows"));
    assert!(helper_outcome(u32::MAX).unwrap_err().contains("unexpectedly"));
}

#[test]
fn only_a_private_folder_is_trusted() {
    for good in ["O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", "O:SYG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"] {
        assert!(only_administrators(good) && protected(good), "{good}");
    }
    let inherited = "O:BAD:AI(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)";
    assert!(only_administrators(inherited) && !protected(inherited));
    for bad in [
        // Made by a user first: the owner can always change the rest.
        "O:S-1-5-21-1-2-3-1001D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        // What ProgramData hands down.
        "O:BAD:AI(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIIOID;GA;;;CO)(A;OICIID;0x1200a9;;;BU)(A;CIID;DCLCRPCR;;;BU)",
        "O:BAD:P(A;;FR;;;S-1-5-21-1-2-3-1001)",
        "O:BAD:P(XA;;FA;;;BA;(Exists x))",
        "O:BAD:NO_ACCESS_CONTROL",
        "O:BAD:",
        "O:BA",
        "D:P(A;;FA;;;BA)",
        "",
    ] {
        assert!(!only_administrators(bad), "{bad}");
    }
}

#[test]
fn the_service_says_when_it_is_out_of_date() {
    let exe = r"C:\ProgramData\OpenDesk\bin\OpenDesk.exe";
    let id = new_setup_id();
    assert!(valid_setup_id(&id) && id != new_setup_id());
    let installed = |command: &str| Installed::from_command(true, command, exe);
    let service = Installed { running: true, version: Some(VERSION.into()), setup: Some(id.clone()) };
    assert_eq!(installed(&format!("{exe} --opendesk-service {VERSION_ARG} {VERSION} {SETUP_ARG} {id}")), service);
    assert_eq!(installed(&format!("\"{}\" --opendesk-service {VERSION_ARG} {VERSION} {SETUP_ARG} {id}", exe.to_lowercase())), service);
    // Set up before the service had its own copy.
    let legacy = installed(r#""C:\Users\a\AppData\Local\OpenDesk\OpenDesk.exe" --opendesk-service --opendesk-data-dir "C:\x""#);
    assert_eq!(legacy, Installed { running: false, version: None, setup: None });

    let mut config = config();
    let says = |service: &Installed, config: &Config| needs_update(service, config, VERSION).unwrap_or_default();
    assert!(says(&service, &config).contains("another account"));
    config.sign_in_service = Some(ServiceRecord::new(&id, &config));
    assert_eq!(says(&service, &config), "");
    assert!(says(&legacy, &config).contains("stopped working"));
    assert!(says(&Installed { running: false, ..service.clone() }, &config).contains("isn't running"));
    assert!(says(&Installed { version: Some("0.1.0".into()), ..service.clone() }, &config).contains("earlier version"));
    // Another account set it up again since.
    let other = Installed { setup: Some(new_setup_id()), ..service.clone() };
    assert!(says(&other, &config).contains("another account"));
    assert!(!config.sign_in_service.as_ref().unwrap().owns(&other));
    // What the app changes by itself is not a change.
    config.recent_ids.push("888888888".into());
    config.company_passwords.push("888888888".into());
    assert_eq!(says(&service, &config), "");
    for change in [|config: &mut Config| config.idle_timeout_minutes = 5, |config: &mut Config| config.id = "222222222".into(), |config: &mut Config| *config = managed(config)] {
        let changed = config.with(change);
        assert!(says(&service, &changed).contains("have changed"));
        // The service made the same change by itself.
        let followed = changed.with(|config| config.sign_in_service = config.sign_in_service.as_ref().map(|record| record.follow(&changed)));
        assert_eq!(says(&service, &followed), "");
    }
}

#[test]
fn a_failed_setup_is_not_recorded_as_done() {
    let config = config();
    let old = Some(ServiceRecord::new("old", &config));
    let there = |setup: &str| Installed { running: false, version: Some(VERSION.into()), setup: Some(setup.into()) };
    assert!(record_after(old.clone(), "new", &config, true, None).unwrap().matches(&config));
    // Nothing of it arrived.
    assert_eq!(record_after(old.clone(), "new", &config, false, Some(&there("old"))), old);
    assert_eq!(record_after(None, "new", &config, false, None), None);
    // It was registered and didn't start.
    let record = record_after(old, "new", &config, false, Some(&there("new"))).unwrap();
    assert!(record.owns(&there("new")) && !record.matches(&config));
}

#[test]
fn a_host_that_keeps_failing_is_started_less_often_and_then_not_at_all() {
    let mut relaunch = Relaunch::default();
    assert_eq!([0; 6].map(|lived| relaunch.after(lived)), [Some(2), Some(4), Some(8), Some(16), Some(32), None]);
    let mut relaunch = Relaunch::default();
    for _ in 0..5 { relaunch.after(0); }
    assert_eq!(relaunch.after(3600), Some(1));
    assert_eq!(relaunch.after(0), Some(2));
}

struct Policy { value: std::cell::RefCell<Option<Option<u32>>>, broken: bool }
impl PolicyValue for Policy {
    fn read(&self) -> Option<Option<u32>> { *self.value.borrow() }
    fn allow(&self) -> io::Result<()> {
        if self.broken { return Err(io::Error::other("denied")); }
        *self.value.borrow_mut() = Some(Some(1));
        Ok(())
    }
    fn remove(&self) -> io::Result<()> {
        *self.value.borrow_mut() = None;
        Ok(())
    }
}

#[test]
fn the_ctrl_alt_del_policy_is_only_borrowed() {
    let dir = temp_dir("service-sas");
    fs::create_dir_all(&dir).unwrap();
    let send = |policy: &Policy| {
        let mut during = None;
        let result = with_sas_policy(policy, &dir, || during = Some(policy.read()));
        assert!(!dir.join(SAS_MARKER).exists());
        (result, during, policy.read())
    };
    let policy = |value| Policy { value: std::cell::RefCell::new(value), broken: false };
    assert_eq!(send(&policy(None)), (Ok(()), Some(Some(Some(1))), None));
    // Someone's decision stays, whatever it is.
    assert_eq!(send(&policy(Some(Some(3)))), (Ok(()), Some(Some(Some(3))), Some(Some(3))));
    assert_eq!(send(&policy(Some(Some(0)))), (Err(SecureAttentionError::Blocked), None, Some(Some(0))));
    let (result, during, _) = send(&Policy { broken: true, ..policy(None) });
    assert!(matches!(result, Err(SecureAttentionError::Failed(_))) && during.is_none());

    // The service was killed in between.
    let left = policy(Some(Some(1)));
    undo_sas_policy(&left, &dir).unwrap();
    assert_eq!(left.read(), Some(Some(1)), "an administrator set it");
    fs::write(dir.join(SAS_MARKER), b"").unwrap();
    undo_sas_policy(&left, &dir).unwrap();
    assert!(left.read().is_none() && !dir.join(SAS_MARKER).exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn start_problems_are_logged_without_growing_forever() {
    let dir = temp_dir("service-log");
    note_start(&dir, "one");
    note_start(&dir, "two");
    let log = dir.join("logs").join("service-starts.log");
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.lines().count() == 2 && text.contains(" one\n") && text.ends_with(" two\n"));
    fs::write(&log, vec![b'x'; 200 * 1024]).unwrap();
    note_start(&dir, "three");
    assert!(fs::metadata(&log).unwrap().len() < 100);
    let _ = fs::remove_dir_all(dir);
}
