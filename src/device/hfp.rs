//! Classic Bluetooth hands-free devices. Read the Windows profile property,
//! never open an audio stream, initiate a connection or send an AT command.
use super::{
    Cancellation, Candidate, DeviceDescriptor, DeviceError, DeviceKind, DiscoveryReport,
    PowerState, ProtocolAdapter, Reading, diagnostics::guid_bytes,
};
use std::time::{Duration, Instant};
use windows_sys::{
    Win32::{
        Devices::{
            Bluetooth::{BLUETOOTH_DEVICE_INFO, BluetoothGetDeviceInfo},
            DeviceAndDriverInstallation::{
                CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
                CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW, CM_Locate_DevNodeW, CR_SUCCESS,
            },
            Properties::{
                DEVPKEY_Device_ContainerId, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_GUID,
                DEVPROP_TYPE_STRING,
            },
        },
        Foundation::{DEVPROPKEY, ERROR_NOT_FOUND, ERROR_SUCCESS},
    },
    core::GUID,
    w,
};

pub(super) struct HfpAdapter;
const PROVIDER: &str = "hfp";
const HANDSFREE: &str = r"BTHENUM\{0000111E-0000-1000-8000-00805F9B34FB}";
const ADDRESS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a),
    pid: 1,
};
// The battery property lives on the 111E service devnode, not the parent.
// It can outlive a connection, including when Windows still lists it as present.
const BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5),
    pid: 2,
};

impl ProtocolAdapter for HfpAdapter {
    fn name(&self) -> &'static str {
        PROVIDER
    }
    fn owns(&self, id: &str) -> bool {
        id.starts_with("hfp:")
    }
    fn discover(&self, cancel: &Cancellation) -> Result<Vec<Candidate>, DeviceError> {
        self.discover_report(cancel).map(|report| report.candidates)
    }
    fn discover_report(&self, cancel: &Cancellation) -> Result<DiscoveryReport, DeviceError> {
        scan(None, cancel)
    }
    fn read(&self, id: &str, cancel: &Cancellation) -> Result<Reading, DeviceError> {
        let report = scan(Some(id), cancel)?;
        if let Some(candidate) = report
            .candidates
            .into_iter()
            .find(|c| c.descriptor.id == id)
        {
            return candidate
                .reading
                .ok_or_else(|| candidate.error.unwrap_or(DeviceError::NotFound));
        }
        match report.failures.into_iter().next() {
            Some((_, message)) => Err(DeviceError::Unavailable(message)),
            None => Err(DeviceError::NotFound),
        }
    }
}

fn check(cancel: &Cancellation, start: Instant) -> Result<(), DeviceError> {
    cancel.check()?;
    if start.elapsed() >= Duration::from_secs(2) {
        return Err(DeviceError::Unavailable("蓝牙耳机枚举超时".into()));
    }
    Ok(())
}

fn is_handsfree(instance: &[u16]) -> bool {
    instance.len() > HANDSFREE.len()
        && matches!(instance[HANDSFREE.len()], 0x5f | 0x5c)
        && instance
            .iter()
            .zip(HANDSFREE.bytes())
            .all(|(&w, b)| w <= 127 && (w as u8).eq_ignore_ascii_case(&b))
}

fn scan(target: Option<&str>, cancel: &Cancellation) -> Result<DiscoveryReport, DeviceError> {
    let start = Instant::now();
    cancel.check()?;
    let mut ids = vec![0u16; 65536];
    let code = unsafe {
        CM_Get_Device_ID_ListW(
            w!("BTHENUM"),
            ids.as_mut_ptr(),
            ids.len() as u32,
            CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT,
        )
    };
    if code != CR_SUCCESS {
        return Err(DeviceError::Io(format!("BTHENUM 列表读取失败 (CM {code})")));
    }
    let mut report = DiscoveryReport::default();
    // The terminating NUL of each MULTI_SZ entry is required by CM_Locate_DevNodeW.
    for instance in ids
        .split_inclusive(|word| *word == 0)
        .take_while(|s| s.len() > 1)
    {
        check(cancel, start)?;
        if !is_handsfree(instance) {
            continue;
        }
        match query(instance, target, cancel) {
            Ok(Some(candidate)) => {
                if !report
                    .candidates
                    .iter()
                    .any(|c| c.descriptor.id == candidate.descriptor.id)
                {
                    report.candidates.push(candidate);
                }
            }
            Ok(None) | Err(DeviceError::NotFound) => {}
            Err(DeviceError::Cancelled) => return Err(DeviceError::Cancelled),
            Err(err) => report.failures.push((PROVIDER.into(), err.to_string())),
        }
    }
    check(cancel, start)?;
    Ok(report)
}

fn property<const N: usize>(
    node: u32,
    key: &DEVPROPKEY,
    expected: u32,
) -> Result<[u8; N], DeviceError> {
    let mut bytes = [0; N];
    let mut kind = 0;
    let mut size = N as u32;
    let code =
        unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, bytes.as_mut_ptr(), &mut size, 0) };
    if code != CR_SUCCESS {
        return Err(DeviceError::Unavailable(format!(
            "耳机属性读取失败 (CM {code})"
        )));
    }
    if kind != expected || size != N as u32 {
        return Err(DeviceError::Protocol("耳机属性类型或长度不符".into()));
    }
    Ok(bytes)
}

fn parse_address(raw: [u8; 26]) -> Result<u64, DeviceError> {
    let mut address = 0;
    for pair in raw[..24].chunks_exact(2) {
        let digit = char::from(pair[0])
            .to_digit(16)
            .filter(|_| pair[1] == 0)
            .ok_or_else(|| DeviceError::Protocol("蓝牙地址格式无效".into()))?;
        address = (address << 4) | u64::from(digit);
    }
    if address == 0 || raw[24..] != [0, 0] {
        return Err(DeviceError::Protocol("蓝牙地址无效".into()));
    }
    Ok(address)
}

fn connected_device(address: u64) -> Result<String, DeviceError> {
    let mut info = BLUETOOTH_DEVICE_INFO {
        dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        ..Default::default()
    };
    info.Address.Anonymous.ullLong = address;
    // NULL selects the system radio lookup. No inquiry, discovery or pairing.
    let code = unsafe { BluetoothGetDeviceInfo(std::ptr::null_mut(), &mut info) };
    if code == ERROR_NOT_FOUND {
        return Err(DeviceError::NotFound);
    }
    if code != ERROR_SUCCESS {
        return Err(DeviceError::Io(format!(
            "BluetoothGetDeviceInfo (Win32 {code})"
        )));
    }
    paired_name(&info, address)
}

fn paired_name(info: &BLUETOOTH_DEVICE_INFO, address: u64) -> Result<String, DeviceError> {
    if info.fAuthenticated == 0
        || info.fConnected == 0
        || unsafe { info.Address.Anonymous.ullLong } != address
    {
        return Err(DeviceError::NotFound);
    }
    let end = info
        .szName
        .iter()
        .position(|&v| v == 0)
        .unwrap_or(info.szName.len());
    let name = String::from_utf16_lossy(&info.szName[..end])
        .trim()
        .to_owned();
    Ok(if name.is_empty() {
        "蓝牙耳机".into()
    } else {
        name
    })
}

fn query(
    instance: &[u16],
    target: Option<&str>,
    cancel: &Cancellation,
) -> Result<Option<Candidate>, DeviceError> {
    if instance.last() != Some(&0) {
        return Err(DeviceError::Protocol("耳机节点标识不完整".into()));
    }
    let mut node = 0;
    let code = unsafe { CM_Locate_DevNodeW(&mut node, instance.as_ptr(), 0) };
    if code != CR_SUCCESS {
        return Err(DeviceError::Unavailable(format!(
            "耳机节点发生变化 (CM {code})"
        )));
    }
    let guid = property::<16>(node, &DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID)?;
    if guid == [0; 16] {
        return Err(DeviceError::Protocol("缺少耳机容器标识".into()));
    }
    let physical = guid_bytes(&guid);
    if target.is_some_and(|id| id.strip_prefix("hfp:") != Some(&physical)) {
        return Ok(None);
    }
    let address = parse_address(property(node, &ADDRESS, DEVPROP_TYPE_STRING)?)?;
    observe(
        physical,
        cancel,
        || connected_device(address),
        || property::<1>(node, &BATTERY, DEVPROP_TYPE_BYTE).map(|v| v[0]),
    )
    .map(Some)
}

fn observe(
    physical: String,
    cancel: &Cancellation,
    mut connected: impl FnMut() -> Result<String, DeviceError>,
    battery: impl FnOnce() -> Result<u8, DeviceError>,
) -> Result<Candidate, DeviceError> {
    cancel.check()?;
    let name = connected()?;
    let result = battery()
        .and_then(|pct| Reading::from_percent(name.clone(), pct, PowerState::Unknown(255)));
    cancel.check()?;
    connected()?; // Drop even a valid percentage if the headset disconnected during the read.
    let (reading, error) = match result {
        Ok(value) => (Some(value), None),
        Err(DeviceError::Cancelled) => return Err(DeviceError::Cancelled),
        Err(e) => (None, Some(e)),
    };
    Ok(Candidate {
        descriptor: DeviceDescriptor {
            id: format!("hfp:{physical}"),
            physical_id: physical,
            endpoint: Some("111e".into()),
            recoverable: true,
            kind: DeviceKind::Headset,
            name,
            supported: reading.is_some(),
            provider: PROVIDER.into(),
        },
        reading,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::Manager;
    use std::path::PathBuf;

    fn fixture(key: &str, name: &str, pct: u8) -> Candidate {
        observe(
            format!("container:{key}"),
            &Cancellation::default(),
            || Ok(name.into()),
            || Ok(pct),
        )
        .unwrap()
    }

    #[test]
    fn only_handsfree_service_ids_match() {
        let matches = |s: &str| is_handsfree(&s.encode_utf16().collect::<Vec<_>>());
        let node = format!(r"{HANDSFREE}_VID&0002054C_PID&0D58\fixture");
        assert!(matches(&node.to_lowercase()));
        assert!(matches(&format!(r"{HANDSFREE}\fixture")));
        assert!(!matches(&node.replace("111E", "110B")));
        assert!(!matches(&node.replace("111E", "111F")));
        assert!(!matches(&node.replace("BTHENUM", "USB")));
        assert!(!matches("WH-1000XM4 Hands-Free AG"));
        assert!(!matches(&format!("{HANDSFREE}suffix")));
    }

    #[test]
    fn strict_address_bytes_preserve_leading_zeroes() {
        let raw = |s: &str| -> [u8; 26] {
            s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        };
        let mut valid = raw("0012aBCd1234");
        assert_eq!(parse_address(valid).unwrap(), 0x0012abcd1234);
        for s in [
            "000000000000",
            "1122334455XY",
            " 123456789ab",
            "aa:bb:cc:ddd",
        ] {
            assert!(parse_address(raw(s)).is_err());
        }
        valid[25] = 1;
        assert!(parse_address(valid).is_err());
        valid[25] = 0;
        valid[3] = 1;
        assert!(parse_address(valid).is_err());
    }

    #[test]
    fn paired_connected_address_is_required_even_with_a_remembered_name() {
        let mut info = BLUETOOTH_DEVICE_INFO {
            fAuthenticated: 8,
            fRemembered: 16,
            fConnected: 32,
            ..Default::default()
        };
        info.Address.Anonymous.ullLong = 42;
        let name: Vec<u16> = "NANK-Clip Super".encode_utf16().collect();
        info.szName[..name.len()].copy_from_slice(&name);
        assert_eq!(paired_name(&info, 42).unwrap(), "NANK-Clip Super");
        assert!(matches!(paired_name(&info, 43), Err(DeviceError::NotFound)));
        info.fConnected = 0;
        assert!(matches!(paired_name(&info, 42), Err(DeviceError::NotFound)));
        info.fConnected = 1;
        info.fAuthenticated = 0;
        assert!(matches!(paired_name(&info, 42), Err(DeviceError::NotFound)));
    }

    #[test]
    fn offline_and_drop_during_property_read_never_report_cached_percentage() {
        let cancel = Cancellation::default();
        let disconnected = observe(
            "fixture".into(),
            &cancel,
            || Err(DeviceError::NotFound),
            || panic!("offline cache must not be read"),
        );
        assert!(matches!(disconnected, Err(DeviceError::NotFound)));
        let mut calls = 0;
        let raced = observe(
            "fixture".into(),
            &cancel,
            || {
                calls += 1;
                if calls == 1 {
                    Ok("NANK-Clip Super".into())
                } else {
                    Err(DeviceError::NotFound)
                }
            },
            || Ok(100),
        );
        assert!(matches!(raced, Err(DeviceError::NotFound)));
        assert_eq!(calls, 2);
    }

    #[test]
    fn cancellation_and_deadline_do_not_publish_partial_results() {
        let cancel = Cancellation::default();
        assert!(check(&cancel, Instant::now() - Duration::from_secs(3)).is_err());
        let attempt = observe(
            "fixture".into(),
            &cancel,
            || Ok("WH-1000XM4".into()),
            || {
                cancel.cancel();
                Ok(60)
            },
        );
        assert!(matches!(attempt, Err(DeviceError::Cancelled)));
        assert!(matches!(
            HfpAdapter.discover(&cancel),
            Err(DeviceError::Cancelled)
        ));
        assert!(matches!(
            HfpAdapter.read("hfp:test", &cancel),
            Err(DeviceError::Cancelled)
        ));
    }

    #[test]
    fn valid_extremes_unknown_charging_and_invalid_or_missing_data() {
        for pct in [0, 1, 60, 100] {
            let c = fixture("a", "WH-1000XM4", pct);
            assert!(c.descriptor.supported);
            assert_eq!(c.descriptor.kind, DeviceKind::Headset);
            let reading = c.reading.unwrap();
            assert_eq!(reading.normalized_percent(), pct);
            assert_eq!(reading.power_state, PowerState::Unknown(255));
        }
        for pct in [101, 255] {
            let c = fixture("b", "NANK-Clip Super", pct);
            assert!(!c.descriptor.supported);
            assert!(c.reading.is_none() && matches!(c.error, Some(DeviceError::Protocol(_))));
        }
        let missing = observe(
            "fixture".into(),
            &Cancellation::default(),
            || Ok("Headset".into()),
            || Err(DeviceError::Unavailable("no battery property".into())),
        )
        .unwrap();
        assert!(!missing.descriptor.supported && missing.reading.is_none());
    }

    #[test]
    fn manual_selection_same_name_isolation_failed_read_and_recovery() {
        let mut manager = Manager::default();
        let a = fixture("a", "WH-1000XM4", 60);
        let b = fixture("b", "WH-1000XM4", 90);
        let id = a.descriptor.id.clone();
        manager.merge(vec![a, b], 10);
        assert_eq!(manager.selected().count(), 0);
        assert!(manager.select(&id));
        manager.merge(
            vec![
                fixture("a", "WH-1000XM4", 255),
                fixture("b", "WH-1000XM4", 80),
            ],
            11,
        );
        let first = manager.visible().next().unwrap();
        assert_eq!(first.last_success, Some(10));
        assert_eq!(first.reading.as_ref().unwrap().normalized_percent(), 60);
        assert!(first.error.is_some());
        assert_eq!(
            manager.devices[1]
                .reading
                .as_ref()
                .unwrap()
                .normalized_percent(),
            80
        );
        manager.apply(&id, Err(DeviceError::NotFound), 12);
        assert_eq!(manager.visible().count(), 0);
        manager.merge(vec![fixture("a", "Renamed", 50)], 13);
        let visible = manager.visible().next().unwrap();
        assert_eq!(visible.descriptor.name, "Renamed");
        assert_eq!(visible.last_success, Some(13));
        assert!(visible.error.is_none());
        assert_eq!(visible.reading.as_ref().unwrap().normalized_percent(), 50);
    }

    #[test]
    fn saved_headsets_wait_for_connection_after_restart_and_rejoin_independently() {
        let sony = fixture("a", "WH-1000XM4", 60);
        let nank = fixture("b", "NANK-Clip Super", 100);
        let mut m = Manager::default();
        m.merge(vec![sony.clone(), nank.clone()], 10);
        assert!(m.select(&sony.descriptor.id) && m.select(&nank.descriptor.id));
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!(".build/tmp/hfp-{}.state", std::process::id()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        m.save(&path);
        assert!(m.persistence_error.is_none());
        let mut m = Manager::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(m.selected().count(), 2);
        assert_eq!(m.visible().count(), 0);
        m.merge(vec![sony.clone()], 11);
        assert_eq!(m.visible().count(), 1);
        assert_eq!(m.visible().next().unwrap().descriptor.name, "WH-1000XM4");
        m.merge(vec![sony, fixture("b", "NANK-Clip Super", 80)], 12);
        assert_eq!(m.visible().count(), 2);
        assert_eq!(
            m.visible()
                .nth(1)
                .unwrap()
                .reading
                .as_ref()
                .unwrap()
                .normalized_percent(),
            80
        );
        m.remove(&nank.descriptor.id);
        m.merge(vec![nank], 13);
        assert_eq!(m.visible().count(), 0);
    }
}
