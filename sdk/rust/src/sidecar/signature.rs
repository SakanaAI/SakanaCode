//! The code-signing requirement both ends put on each other.

use std::ffi::CString;

use core_foundation::base::{CFType, CFTypeRef, OSStatus, TCFType, TCFTypeRef};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

/// `kSecCSSigningInformation`.
const SIGNING_INFORMATION: u32 = 1 << 1;
/// `kSecCodeSignatureRuntime`.
const HARDENED_RUNTIME: i64 = 1 << 16;

#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecCodeInfoTeamIdentifier: CFStringRef;
    static kSecCodeInfoFlags: CFStringRef;
    fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> OSStatus;
    fn SecCodeCopySigningInformation(
        code: CFTypeRef,
        flags: u32,
        information: *mut CFDictionaryRef,
    ) -> OSStatus;
}

/// "Signed by the team that signed this program, as one of `identifiers`"
/// (any program of the team when empty), in the requirement language. An ad
/// hoc or unsigned build has no team to ask for, and one signed without the
/// Hardened Runtime lets any program load code into it and speak as it, so
/// neither gets a requirement or a channel.
pub(crate) fn peer(identifiers: &[&str]) -> Result<CString, String> {
    // Safety: each call fills its out-parameter with an owned reference.
    let this: CFType = copied(|code| unsafe { SecCodeCopySelf(0, code) })?;
    let info: CFDictionary<CFString, CFType> = copied(|info| unsafe {
        SecCodeCopySigningInformation(this.as_CFTypeRef(), SIGNING_INFORMATION, info)
    })?;
    // Safety: a framework constant, alive for the life of the process.
    let team = info.find(unsafe { kSecCodeInfoTeamIdentifier });
    let team = team
        .and_then(|team| team.downcast::<CFString>())
        .ok_or("this program is not signed by a team, so it cannot check who it talks to")?;
    // Safety: as above.
    let flags = info.find(unsafe { kSecCodeInfoFlags });
    let flags = flags.and_then(|flags| flags.downcast::<CFNumber>());
    if flags.and_then(|flags| flags.to_i64()).unwrap_or(0) & HARDENED_RUNTIME == 0 {
        return Err(
            "this program is signed without the Hardened Runtime, so other code \
                    could run inside it and use the channel"
                .to_owned(),
        );
    }
    requirement(&team.to_string(), identifiers)
}

/// Any Apple-issued certificate of `team`: Developer ID for a release, a
/// development certificate for a local signed build.
fn requirement(team: &str, identifiers: &[&str]) -> Result<CString, String> {
    // Both land inside quoted strings of the requirement language.
    if team.is_empty() || !team.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!("unexpected team identifier {team:?}"));
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
    let mut text = format!("anchor apple generic and certificate leaf[subject.OU] = \"{team}\"");
    let mut joiner = " and (";
    for identifier in identifiers {
        if identifier.is_empty() || !identifier.bytes().all(plain) {
            return Err(format!("unexpected signing identifier {identifier:?}"));
        }
        text.push_str(&format!("{joiner}identifier \"{identifier}\""));
        joiner = " or ";
    }
    if !identifiers.is_empty() {
        text.push(')');
    }
    Ok(CString::new(text).expect("no NUL in the checked characters"))
}

/// Run a `Copy` call and own what it returns.
fn copied<T: TCFType>(call: impl FnOnce(*mut T::Ref) -> OSStatus) -> Result<T, String> {
    // Safety: a null reference, only ever written by `call`.
    let mut out = unsafe { T::Ref::from_void_ptr(std::ptr::null()) };
    let status = call(&mut out);
    if status != 0 || out.as_void_ptr().is_null() {
        return Err(format!(
            "reading this program's signature failed ({status})"
        ));
    }
    // Safety: a successful Copy call returns a +1 reference.
    Ok(unsafe { T::wrap_under_create_rule(out) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_requirement_string() {
        assert!(requirement("A\" or anchor apple", &[]).is_err());
        assert!(requirement("", &[]).is_err());
        assert!(requirement("ABCDE12345", &["a\" or identifier \"b"]).is_err());
        assert!(requirement("ABCDE12345", &[""]).is_err());
    }

    #[test]
    fn identifiers_narrow_the_team() {
        let team = "anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\"";
        let text = |identifiers| requirement("ABCDE12345", identifiers).unwrap();
        assert_eq!(text(&[]).to_str().unwrap(), team);
        assert_eq!(
            text(&["ai.x.app", "ai.x.cli"]).to_str().unwrap(),
            format!("{team} and (identifier \"ai.x.app\" or identifier \"ai.x.cli\")")
        );
    }

    /// `cargo test` builds are ad hoc signed at most.
    #[test]
    fn an_unsigned_program_gets_no_channel() {
        assert!(peer(&[]).is_err());
        assert!(crate::sidecar::usable().is_err());
    }
}
