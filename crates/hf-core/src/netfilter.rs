//! Netfilter's legacy table interface (`iptables`/`ip6tables`).
//!
//! `iptables-restore` reads a table with `getsockopt(IPT_SO_GET_INFO)` and
//! `getsockopt(IPT_SO_GET_ENTRIES)` on a raw socket, edits it in userspace,
//! and writes the whole table back with `setsockopt(IPT_SO_SET_REPLACE)`.
//! Android's `netd` drives it at boot to build its firewall chains. Here
//! each table is kept exactly as userspace last wrote it (the binary entry
//! blob and the hook offsets), starting from the kernel's built-in chains
//! with an ACCEPT policy. Rules are stored, never applied: there is no
//! packet path yet.

use std::collections::HashMap;

const EINVAL: i64 = 22;
const ENOENT: i64 = 2;
const EFAULT: i64 = 14;

// getsockopt / setsockopt option names (the same for IPv4 and IPv6).
pub const SO_GET_INFO: u64 = 64;
pub const SO_GET_ENTRIES: u64 = 65;
pub const SO_GET_REVISION_MATCH: u64 = 66;
pub const SO_GET_REVISION_TARGET: u64 = 67;
pub const SO_SET_REPLACE: u64 = 64;
pub const SO_SET_ADD_COUNTERS: u64 = 65;

// Hooks.
const PRE_ROUTING: usize = 0;
const LOCAL_IN: usize = 1;
const FORWARD: usize = 2;
const LOCAL_OUT: usize = 3;
const POST_ROUTING: usize = 4;

pub struct Table {
    pub valid_hooks: u32,
    pub hook_entry: [u32; 5],
    pub underflow: [u32; 5],
    pub num_entries: u32,
    pub entries: Vec<u8>,
}

/// Bytes of an entry header without its target: `struct ipt_entry` (112)
/// or `struct ip6t_entry` (168).
fn entry_size(v6: bool) -> usize {
    if v6 {
        168
    } else {
        112
    }
}

/// One entry with a target, written at the end of `b`.
fn push_entry(b: &mut Vec<u8>, v6: bool, target: &[u8]) {
    let es = entry_size(v6);
    let start = b.len();
    b.resize(start + es, 0);
    let (to, no) = if v6 { (140, 142) } else { (88, 90) };
    b[start + to..start + to + 2].copy_from_slice(&(es as u16).to_le_bytes());
    b[start + no..start + no + 2].copy_from_slice(&((es + target.len()) as u16).to_le_bytes());
    b.extend_from_slice(target);
}

/// `struct xt_standard_target` with a verdict (ACCEPT is -NF_ACCEPT-1).
fn standard_target(verdict: i32) -> Vec<u8> {
    let mut t = vec![0u8; 40];
    t[0..2].copy_from_slice(&40u16.to_le_bytes());
    t[32..36].copy_from_slice(&verdict.to_le_bytes());
    t
}

/// `struct xt_error_target` ("ERROR", the end of the table).
fn error_target() -> Vec<u8> {
    let mut t = vec![0u8; 64];
    t[0..2].copy_from_slice(&64u16.to_le_bytes());
    t[2..7].copy_from_slice(b"ERROR");
    t[32..37].copy_from_slice(b"ERROR");
    t
}

impl Table {
    /// A table as the kernel creates it: each built-in chain one ACCEPT
    /// policy rule, then the error entry.
    fn builtin(v6: bool, hooks: &[usize]) -> Table {
        const NF_ACCEPT_VERDICT: i32 = -2;
        let mut t = Table { valid_hooks: 0, hook_entry: [0; 5], underflow: [0; 5], num_entries: 0, entries: Vec::new() };
        for &h in hooks {
            let off = t.entries.len() as u32;
            t.valid_hooks |= 1 << h;
            t.hook_entry[h] = off;
            t.underflow[h] = off;
            push_entry(&mut t.entries, v6, &standard_target(NF_ACCEPT_VERDICT));
            t.num_entries += 1;
        }
        push_entry(&mut t.entries, v6, &error_target());
        t.num_entries += 1;
        t
    }

    /// `struct ipt_getinfo` (84 bytes).
    pub fn info(&self, name: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 84];
        let n = name.len().min(31);
        b[..n].copy_from_slice(&name[..n]);
        b[32..36].copy_from_slice(&self.valid_hooks.to_le_bytes());
        for i in 0..5 {
            b[36 + 4 * i..40 + 4 * i].copy_from_slice(&self.hook_entry[i].to_le_bytes());
            b[56 + 4 * i..60 + 4 * i].copy_from_slice(&self.underflow[i].to_le_bytes());
        }
        b[76..80].copy_from_slice(&self.num_entries.to_le_bytes());
        b[80..84].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        b
    }
}

/// The tables of both families, by (IPv6?, name).
pub struct Tables {
    tables: HashMap<(bool, String), Table>,
}

impl Default for Tables {
    fn default() -> Self {
        let mut tables = HashMap::new();
        for v6 in [false, true] {
            let all = [PRE_ROUTING, LOCAL_IN, FORWARD, LOCAL_OUT, POST_ROUTING];
            tables.insert((v6, "filter".into()), Table::builtin(v6, &[LOCAL_IN, FORWARD, LOCAL_OUT]));
            tables.insert((v6, "nat".into()), Table::builtin(v6, &[PRE_ROUTING, LOCAL_IN, LOCAL_OUT, POST_ROUTING]));
            tables.insert((v6, "mangle".into()), Table::builtin(v6, &all));
            tables.insert((v6, "raw".into()), Table::builtin(v6, &[PRE_ROUTING, LOCAL_OUT]));
        }
        Tables { tables }
    }
}

/// The table name at the start of a request (NUL-terminated, 32 bytes).
fn name_of(req: &[u8]) -> String {
    let n = &req[..req.len().min(32)];
    String::from_utf8_lossy(&n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())]).into_owned()
}

impl Tables {
    /// `getsockopt`: `req` is the caller's buffer as passed in; the answer
    /// replaces it.
    pub fn get(&self, v6: bool, opt: u64, req: &[u8]) -> Result<Vec<u8>, i64> {
        match opt {
            SO_GET_INFO => {
                let name = name_of(req);
                let t = self.tables.get(&(v6, name.clone())).ok_or(ENOENT)?;
                Ok(t.info(name.as_bytes()))
            }
            SO_GET_ENTRIES => {
                // struct ipt_get_entries: name, size, then the entries.
                if req.len() < 40 {
                    return Err(EINVAL);
                }
                let t = self.tables.get(&(v6, name_of(req))).ok_or(ENOENT)?;
                let size = u32::from_le_bytes(req[32..36].try_into().unwrap()) as usize;
                if size != t.entries.len() || req.len() < 40 + size {
                    return Err(EINVAL);
                }
                let mut b = req[..40].to_vec();
                b.extend_from_slice(&t.entries);
                Ok(b)
            }
            // Every match and target revision is "supported".
            SO_GET_REVISION_MATCH | SO_GET_REVISION_TARGET => Ok(req.to_vec()),
            _ => Err(ENOENT),
        }
    }

    /// `setsockopt(SO_SET_REPLACE)`: install a new table. Returns where the
    /// old counters go and how many (the caller writes zeros there).
    pub fn replace(&mut self, v6: bool, req: &[u8]) -> Result<(u64, u32), i64> {
        // struct ipt_replace: name, valid_hooks, num_entries, size,
        // hook_entry[5], underflow[5], num_counters, counters, entries.
        if req.len() < 96 {
            return Err(EINVAL);
        }
        let u = |o: usize| u32::from_le_bytes(req[o..o + 4].try_into().unwrap());
        let name = name_of(req);
        let (valid_hooks, num_entries, size) = (u(32), u(36), u(40) as usize);
        if req.len() < 96 + size {
            return Err(EFAULT);
        }
        let old = self.tables.get(&(v6, name.clone())).ok_or(ENOENT)?;
        if valid_hooks != old.valid_hooks || num_entries == 0 {
            return Err(EINVAL);
        }
        let mut t = Table { valid_hooks, hook_entry: [0; 5], underflow: [0; 5], num_entries, entries: req[96..96 + size].to_vec() };
        for i in 0..5 {
            t.hook_entry[i] = u(44 + 4 * i);
            t.underflow[i] = u(64 + 4 * i);
        }
        let (num_counters, counters) = (u(84), u64::from_le_bytes(req[88..96].try_into().unwrap()));
        if num_counters != old.num_entries {
            return Err(EINVAL);
        }
        self.tables.insert((v6, name), t);
        Ok((counters, num_counters))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_replace_a_table() {
        let mut t = Tables::default();
        let mut req = vec![0u8; 84];
        req[..6].copy_from_slice(b"filter");
        let info = t.get(false, SO_GET_INFO, &req).unwrap();
        assert_eq!(u32::from_le_bytes(info[32..36].try_into().unwrap()), 0b1110, "INPUT, FORWARD, OUTPUT");
        assert_eq!(u32::from_le_bytes(info[76..80].try_into().unwrap()), 4, "3 policies + error");
        let size = u32::from_le_bytes(info[80..84].try_into().unwrap());
        assert_eq!(size, 3 * 152 + 176);
        let mut ge = vec![0u8; 40 + size as usize];
        ge[..6].copy_from_slice(b"filter");
        ge[32..36].copy_from_slice(&size.to_le_bytes());
        let entries = t.get(false, SO_GET_ENTRIES, &ge).unwrap()[40..].to_vec();
        // Write it back unchanged.
        let mut rep = vec![0u8; 96];
        rep[..6].copy_from_slice(b"filter");
        rep[32..36].copy_from_slice(&0b1110u32.to_le_bytes());
        rep[36..40].copy_from_slice(&4u32.to_le_bytes());
        rep[40..44].copy_from_slice(&size.to_le_bytes());
        rep[44..84].copy_from_slice(&info[36..76]);
        rep[84..88].copy_from_slice(&4u32.to_le_bytes());
        rep[88..96].copy_from_slice(&0x1000u64.to_le_bytes());
        rep.extend(&entries);
        assert_eq!(t.replace(false, &rep), Ok((0x1000, 4)));
        assert_eq!(t.get(true, SO_GET_INFO, &req).unwrap()[80..84], (3 * 208u32 + 232).to_le_bytes(), "IPv6 entries are larger");
    }
}
