//! The Windows side of the VM: the Host Compute Service, which WSL 2 also uses, its network and its disk.
//! The configuration follows hyperbutler's (Apache-2.0).

use anyhow::{Context, Result, bail};
use std::{
    ffi::CStr,
    hash::{DefaultHasher, Hash, Hasher},
    iter::successors,
    mem::{size_of, zeroed},
    os::windows::io::AsRawHandle,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, LocalFree},
        NetworkManagement::IpHelper::{FIXED_INFO_W2KSP1, GetNetworkParams},
        Security::{Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW}, CheckTokenMembership, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        Storage::Vhd::*,
        System::{
            Com::CoTaskMemFree,
            HostComputeNetwork::*,
            HostComputeSystem::*,
            IO::DeviceIoControl,
            Ioctl::FSCTL_SET_SPARSE,
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{GUID, HRESULT, PWSTR},
};

/// What the VM's network has that other VMs' must not: each user's own, so that several can run theirs.
struct Net {
    hash: u64,
    /// Which of a few subnets, as another program may use one.
    subnet: u8,
}

const SUBNETS: u8 = 8;

impl Net {
    fn new(user: &str) -> Net {
        let mut h = DefaultHasher::new();
        user.hash(&mut h);
        Net { hash: h.finish(), subnet: 0 }
    }
    fn id(&self, what: u8) -> GUID {
        GUID::from_u128((self.hash as u128) << 64 | 0x8e1d_666f_7267_6500 | what as u128)
    }
    fn network(&self) -> GUID {
        self.id(self.subnet)
    }
    fn endpoint(&self) -> GUID {
        self.id(0xff)
    }
    fn name(&self) -> String {
        format!("forge-{:016x}", self.hash)
    }
    fn mac(&self) -> String {
        let [a, b, ..] = self.hash.to_le_bytes();
        format!("00-15-5D-F0-{a:02X}-{b:02X}")
    }
    /// An address in 172.31.x.0/24.
    fn ip(&self, host: u8) -> String {
        format!("172.31.{}.{host}", (self.hash >> 16) as u8 ^ self.subnet)
    }
}

/// The disk's size limit; its file grows with what is in it.
const DISK: u64 = 256 << 30;

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    std::os::windows::ffi::OsStrExt::encode_wide(s.as_ref()).chain([0]).collect()
}

unsafe fn text(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe {
        let len = (0..).take_while(|&i| *p.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

fn check(what: &str, hr: HRESULT, said: &str) -> Result<()> {
    match hr as u32 {
        _ if hr >= 0 => Ok(()),
        0x8037011B | 0x80070005 => bail!("Windows doesn't let you run virtual machines yet ({what}: access denied). Use WSL 2: choose it in the app's Settings or set FORGE_ENGINE=wsl. Or set up the forge VM in Settings, which says what right that gives. If you have set it up, sign out of Windows and in again."),
        hr => bail!("{what}: 0x{hr:08X} {said}"),
    }
}

/// Starts an HCS operation and waits for it; its result.
fn call(what: &str, start: impl FnOnce(HCS_OPERATION) -> HRESULT) -> Result<String> {
    unsafe {
        let op = HcsCreateOperation(null(), None);
        if op.is_null() {
            bail!("{what}: {}", std::io::Error::last_os_error());
        }
        let mut doc = null_mut();
        let mut hr = start(op);
        if hr >= 0 {
            hr = HcsWaitForOperationResult(op, 60_000, &mut doc);
        }
        HcsCloseOperation(op);
        let said = text(doc);
        LocalFree(doc.cast());
        check(what, hr, &said)?;
        Ok(said)
    }
}

/// A call to the Host Compute Network service.
fn network(what: &str, f: impl FnOnce(*mut PWSTR) -> HRESULT) -> Result<()> {
    unsafe {
        let mut record = null_mut();
        let hr = f(&mut record);
        let said = text(record);
        CoTaskMemFree(record.cast());
        check(what, hr, &said)
    }
}

/// Ends the VM on every way out; Windows also does when this process dies.
pub struct Vm(HCS_SYSTEM, GUID);

impl Drop for Vm {
    fn drop(&mut self) {
        let _ = call("stop the VM", |op| unsafe { HcsTerminateComputeSystem(self.0, op, null()) }); // it may have powered off
        unsafe { HcsCloseComputeSystem(self.0) };
        delete_endpoint(&self.1);
    }
}

fn delete_endpoint(id: &GUID) {
    let _ = network("", |r| unsafe { HcnDeleteEndpoint(id, r) });
}

/// What the VM is called, from the user's SID.
pub fn user() -> Result<String> {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            bail!("OpenProcessToken: {}", std::io::Error::last_os_error());
        }
        let mut buf = [0u64; 32];
        let mut len = 0;
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size_of::<[u64; 32]>() as u32, &mut len);
        CloseHandle(token);
        let mut sid = null_mut();
        if ok == 0 || ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) == 0 {
            bail!("the user's SID: {}", std::io::Error::last_os_error());
        }
        let s = text(sid);
        LocalFree(sid.cast());
        Ok(s)
    }
}

/// May this process run VMs? Administrators (elevated) and Hyper-V Administrators may.
pub fn allowed() -> bool {
    member("S-1-5-32-544") || member(ADMINISTRATORS)
}

/// Hyper-V Administrators.
pub const ADMINISTRATORS: &str = "S-1-5-32-578";

/// Is this process' user in the group, as of the last sign-in?
pub fn member(group: &str) -> bool {
    unsafe {
        let (mut sid, mut member) = (null_mut(), 0);
        ConvertStringSidToSidW(wide(group).as_ptr(), &mut sid);
        let ok = CheckTokenMembership(null_mut(), sid, &mut member);
        LocalFree(sid);
        ok != 0 && member != 0
    }
}

/// The DNS servers that Windows uses.
pub fn dns() -> Vec<String> {
    let mut buf = vec![0u64; 2048];
    let mut len = (buf.len() * 8) as u32;
    unsafe {
        if GetNetworkParams(buf.as_mut_ptr().cast(), &mut len) != 0 {
            return vec![];
        }
        let first = &(*buf.as_ptr().cast::<FIXED_INFO_W2KSP1>()).DnsServerList;
        successors(Some(first), |s| s.Next.as_ref())
            .map(|s| CStr::from_ptr(s.IpAddress.String.as_ptr().cast()).to_string_lossy().into_owned())
            .filter(|s| s.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| !ip.is_unspecified() && !ip.is_loopback()))
            .take(3)
            .collect()
    }
}

/// A NAT network for the VM, which Windows forgets when it restarts.
fn connect_network(n: &mut Net) -> Result<()> {
    let version = serde_json::json!({ "Major": 2, "Minor": 0 });
    let mut net = null_mut();
    let there = (0..SUBNETS).find(|i| {
        n.subnet = *i;
        network("", |r| unsafe { HcnOpenNetwork(&n.network(), &mut net, r) }).is_ok()
    });
    if there.is_none() {
        let mut create = |i| {
            n.subnet = i;
            let doc = serde_json::json!({
                "Name": n.name(), "Type": "NAT", "Flags": 8, "SchemaVersion": version,
                "Ipams": [{ "Type": "Static", "Subnets": [{
                    "IpAddressPrefix": format!("{}/24", n.ip(0)),
                    "Routes": [{ "NextHop": n.ip(1), "DestinationPrefix": "0.0.0.0/0" }],
                }] }],
            });
            let doc = wide(doc.to_string());
            network("create the VM's network", |r| unsafe { HcnCreateNetwork(&n.network(), doc.as_ptr(), &mut net, r) })
        };
        (1..SUBNETS).fold(create(0), |done, i| done.or_else(|_| create(i)))?;
    }
    delete_endpoint(&n.endpoint()); // a killed run's
    let doc = serde_json::json!({
        "Name": n.name(), "HostComputeNetwork": guid_text(&n.network()), "SchemaVersion": version, "MacAddress": n.mac(),
        "Routes": [{ "NextHop": n.ip(1), "DestinationPrefix": "0.0.0.0/0" }],
        "IpConfigurations": [{ "IpAddress": n.ip(2), "PrefixLength": 24 }],
    });
    let doc = wide(doc.to_string());
    let mut endpoint = null_mut();
    let done = network("connect the VM's network", |r| unsafe { HcnCreateEndpoint(net, &n.endpoint(), doc.as_ptr(), &mut endpoint, r) });
    unsafe {
        HcnCloseNetwork(net);
        if !endpoint.is_null() {
            HcnCloseEndpoint(endpoint);
        }
    }
    done
}

/// Lets Windows take back the parts of the disk's file that the VM no longer uses.
fn make_sparse(path: &Path) -> Result<()> {
    let file = std::fs::File::options().write(true).open(path)?;
    let mut n = 0;
    if unsafe { DeviceIoControl(file.as_raw_handle(), FSCTL_SET_SPARSE, null(), 0, null_mut(), 0, &mut n, null_mut()) } == 0 {
        bail!("make the VM's disk sparse: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn create_disk(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    // Whole or not at all, if this is interrupted.
    let new = path.with_extension("new.vhdx");
    let _ = std::fs::remove_file(&new);
    unsafe {
        let kind = VIRTUAL_STORAGE_TYPE { DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX, VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT };
        let mut p: CREATE_VIRTUAL_DISK_PARAMETERS = zeroed();
        p.Version = CREATE_VIRTUAL_DISK_VERSION_2;
        p.Anonymous.Version2.MaximumSize = DISK;
        p.Anonymous.Version2.BlockSizeInBytes = 1 << 20;
        let mut handle: HANDLE = null_mut();
        let err = CreateVirtualDisk(&kind, wide(&new).as_ptr(), VIRTUAL_DISK_ACCESS_NONE, null_mut(), CREATE_VIRTUAL_DISK_FLAG_NONE, 0, &p, null(), &mut handle);
        if err != 0 {
            bail!("create the VM's disk: {}", std::io::Error::from_raw_os_error(err as i32));
        }
        CloseHandle(handle);
    }
    Ok(std::fs::rename(&new, path)?)
}

/// Starts the VM with the kernel, initrd and disk in `dir`, its console on `pipe`. Also the id that sockets know it by.
pub fn start(dir: &Path, pipe: &str) -> Result<(Vm, GUID)> {
    let (kernel, initrd, disk) = (dir.join("kernel"), dir.join("initrd"), dir.join("disk.vhdx"));
    let user = user()?;
    let name = wide(format!("forge-{user}"));
    create_disk(&disk)?;
    make_sparse(&disk)?;
    for f in [&kernel, &initrd, &disk] {
        check("let the VM open its files", unsafe { HcsGrantVmAccess(name.as_ptr(), wide(f).as_ptr()) }, &f.display().to_string())?;
    }
    let mut net = Net::new(&user);
    connect_network(&mut net)?;
    let mut memory: MEMORYSTATUSEX = unsafe { zeroed() };
    memory.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    unsafe { GlobalMemoryStatusEx(&mut memory) };
    // Windows gives the VM only what it uses, and takes back what it frees.
    // But Linux keeps 1/64 of what it could get to keep track of its pages, used or not: hence no more than 8 GB by default.
    let asked = std::env::var("FORGE_VM_MEMORY").ok().and_then(|gb| gb.parse::<u64>().ok()).map(|gb| gb.min(1024) << 10);
    let megabytes = asked.unwrap_or((memory.ullTotalPhys >> 21).min(8192)).clamp(1024, (memory.ullTotalPhys >> 20).max(1024)) & !1;
    let config = serde_json::json!({
        "SchemaVersion": { "Major": 2, "Minor": 1 },
        "Owner": "forge",
        "ShouldTerminateOnLastHandleClosed": true,
        "VirtualMachine": {
            "StopOnReset": true,
            "Chipset": { "LinuxKernelDirect": {
                "KernelFilePath": kernel,
                "InitRdPath": initrd,
                "KernelCmdLine": format!("console=ttyS0 quiet panic=-1 page_reporting.page_reporting_order=0 forge.ip={}/24 forge.gw={}", net.ip(2), net.ip(1)),
            } },
            "ComputeTopology": {
                "Memory": { "SizeInMB": megabytes, "AllowOvercommit": true, "EnableDeferredCommit": true, "EnableHotHint": true, "EnableColdDiscardHint": true },
                "Processor": { "Count": std::thread::available_parallelism().map_or(2, |n| n.get()) },
            },
            "Devices": {
                "ComPorts": { "0": { "NamedPipe": pipe } },
                "Scsi": { "0": { "Attachments": { "0": { "Type": "VirtualDisk", "Path": disk, "AlwaysAllowSparseFiles": true } } } },
                "NetworkAdapters": { "eth0": { "EndpointId": guid_text(&net.endpoint()), "MacAddress": net.mac() } },
                "HvSocket": { "HvSocketConfig": {
                    "DefaultBindSecurityDescriptor": "D:P",
                    "DefaultConnectSecurityDescriptor": format!("D:P(A;;FA;;;{user})"),
                } },
            },
        },
    });
    let config = wide(config.to_string());
    let mut system: HCS_SYSTEM = null_mut();
    call("create the VM", |op| unsafe { HcsCreateComputeSystem(name.as_ptr(), config.as_ptr(), op, null(), &mut system) })?;
    let vm = Vm(system, net.endpoint());
    call("start the VM", |op| unsafe { HcsStartComputeSystem(vm.0, op, null()) })?;
    let about = call("look at the VM", |op| unsafe { HcsGetComputeSystemProperties(vm.0, op, null()) })?;
    let about: serde_json::Value = serde_json::from_str(&about)?;
    let id = about["RuntimeId"].as_str().and_then(guid).with_context(|| format!("the VM has no RuntimeId: {about}"))?;
    Ok((vm, id))
}

pub fn guid_text(g: &GUID) -> String {
    let d: Vec<_> = g.data4.iter().map(|b| format!("{b:02x}")).collect();
    format!("{:08x}-{:04x}-{:04x}-{}-{}", g.data1, g.data2, g.data3, d[..2].concat(), d[2..].concat())
}

pub fn guid(s: &str) -> Option<GUID> {
    u128::from_str_radix(&s.trim().replace('-', ""), 16).ok().map(GUID::from_u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_have_their_own_network() {
        let (a, mut b) = (Net::new("S-1-5-21-1-1001"), Net::new("S-1-5-21-1-1002"));
        assert!(guid_text(&a.endpoint()) != guid_text(&b.endpoint()) && a.mac() != b.mac());
        let before = (guid_text(&b.network()), b.ip(0));
        b.subnet = 1;
        assert!(guid_text(&b.network()) != before.0 && b.ip(0) != before.1);
        assert_eq!(guid(&guid_text(&a.network())).map(|g| guid_text(&g)), Some(guid_text(&a.network())));
    }
}
