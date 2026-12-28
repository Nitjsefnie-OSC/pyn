//! The second factor at sign-in and the fresh check before sensitive actions.

use anyhow::{Result, bail};
use pyn_proto as api;

use crate::client::{Api, ApiError};
use crate::credentials;
use crate::transport::{Method, Reply};

/// Codes asked for before giving up.
const MAX_CODES: usize = 3;

fn code_of(err: &anyhow::Error) -> Option<&str> {
    err.downcast_ref::<ApiError>().map(|e| e.code.as_str())
}

pub fn is_fresh_required(err: &anyhow::Error) -> bool {
    code_of(err) == Some("fresh_check_required")
}

const ANY_CODE: &str = "Authenticator code or recovery code: ";

fn ask(prompt: &str, retry: bool) -> Result<String> {
    if retry {
        eprintln!("that code was not accepted");
    }
    credentials::read_code(prompt)
}

/// The prompt for the methods a `second_factor_required` listed (a server that lists none gets the general one), or
/// why none of them can be typed here.
fn sign_in_prompt(methods: Option<&[api::SecondFactorMethod]>) -> Result<&'static str> {
    use api::SecondFactorMethod::{Passkey, Recovery, Totp};
    let Some(methods) = methods else {
        return Ok(ANY_CODE);
    };
    match (methods.contains(&Totp), methods.contains(&Recovery)) {
        (true, true) => Ok(ANY_CODE),
        (true, false) => Ok("Authenticator code: "),
        (false, true) => Ok("Recovery code: "),
        (false, false) if methods.contains(&Passkey) => bail!(
            "this account's second factor is a passkey, which `pyn login` cannot use, and it has no recovery codes left; sign in on the web instead"
        ),
        (false, false) => {
            bail!("this account has no second factor that can be used on this server")
        }
    }
}

/// The device proof a password change sets as a cookie; the CLI keeps only its value.
pub fn keep_changed_proof(api: &Api, username: &str, reply: &Reply) {
    if let Some(proof) = device_cookie(&reply.headers) {
        credentials::remember_device_proof(&api.base, username, proof);
    }
}

fn device_cookie(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .filter(|(name, _)| name == "set-cookie")
        .find_map(|(_, value)| {
            let (name, rest) = value.split_once('=')?;
            name.strip_prefix(api::HOST_COOKIE_PREFIX)
                .unwrap_or(name)
                .starts_with(api::DEVICE_COOKIE_PREFIX)
                .then(|| rest.split(';').next().unwrap_or(rest))
        })
}

/// Signs in, asking for the second-factor code when the account has one.
pub fn login(api: &Api, username: &str, password: &str) -> Result<api::CreatedToken> {
    let mut code = None;
    let mut prompt = ANY_CODE;
    let device_proof = credentials::device_proof(&api.base, username)?;
    for attempt in 0..=MAX_CODES {
        let body = api::LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            code: code.take(),
            remember: false,
            device_proof: device_proof.clone(),
        };
        let sent = api.send(api.anonymous(Method::POST, "/v1/login").json(&body));
        match sent {
            Ok(reply) => {
                let made: api::CreatedToken = reply.json()?;
                if let Some(proof) = &made.device_proof {
                    credentials::remember_device_proof(&api.base, username, proof);
                }
                return Ok(made);
            }
            Err(e) if code_of(&e) == Some("second_factor_required") && attempt == 0 => {
                let methods = e
                    .downcast_ref::<ApiError>()
                    .and_then(|e| e.methods.as_deref());
                prompt = sign_in_prompt(methods)?;
                code = Some(ask(prompt, false)?);
            }
            Err(e) if code_of(&e) == Some("second_factor_invalid") && attempt + 1 < MAX_CODES => {
                code = Some(ask(prompt, true)?);
            }
            Err(e) => return Err(e),
        }
    }
    bail!("the second factor was not accepted")
}

/// Passes the second factor again so the credential may do sensitive actions for a while.
pub fn fresh_check(api: &Api) -> Result<()> {
    eprintln!("this action needs a second-factor check");
    let mut retry = false;
    for attempt in 0..MAX_CODES {
        let body = api::CodeRequest {
            code: ask(ANY_CODE, retry)?,
        };
        match api.send(
            api.request(Method::POST, "/v1/me/two-factor/verify")
                .json(&body),
        ) {
            Ok(_) => return Ok(()),
            Err(e) if code_of(&e) == Some("second_factor_invalid") && attempt + 1 < MAX_CODES => {
                retry = true;
            }
            Err(e) => return Err(e),
        }
    }
    bail!("the second factor was not accepted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::SecondFactorMethod::{Passkey, Recovery, Totp};

    #[test]
    fn the_device_proof_is_read_from_its_cookie_only() {
        let header = |v: &str| ("set-cookie".to_string(), v.to_string());
        let name = format!("{}0a1b", api::DEVICE_COOKIE_PREFIX);
        let headers = [
            header("pyn_session=s; Path=/"),
            header(&format!("{name}=pynd1.1.2.3; Path=/; HttpOnly")),
        ];
        assert_eq!(device_cookie(&headers), Some("pynd1.1.2.3"));
        assert_eq!(device_cookie(&headers[..1]), None);
        let secure = header(&format!(
            "{}{name}=pynd1.4; Secure",
            api::HOST_COOKIE_PREFIX
        ));
        assert_eq!(device_cookie(&[secure]), Some("pynd1.4"));
    }

    #[test]
    fn the_prompt_names_only_the_methods_the_account_has() {
        let prompt =
            |m: &[api::SecondFactorMethod]| sign_in_prompt(Some(m)).map_err(|e| e.to_string());
        assert_eq!(prompt(&[Totp, Passkey, Recovery]).unwrap(), ANY_CODE);
        assert_eq!(prompt(&[Totp]).unwrap(), "Authenticator code: ");
        assert_eq!(prompt(&[Passkey, Recovery]).unwrap(), "Recovery code: ");
        assert!(prompt(&[Passkey]).unwrap_err().contains("passkey"));
        assert!(prompt(&[]).is_err());
        assert_eq!(sign_in_prompt(None).unwrap(), ANY_CODE);
    }
}
