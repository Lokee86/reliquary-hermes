use super::master_key::MasterKey;
use crate::config_document::{ConfigDocument, ConfigObject, read_string, take_array, write_string};
use crate::{CodexRefresh, Credential, SecretString};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{Context, SHA256};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

pub(super) const AAD_DOMAIN_V1: &[u8] = b"CVCFG-CREDENTIAL-V1\0";
pub(super) const AAD_DOMAIN_V2: &[u8] = b"CVCFG-CREDENTIAL-V2\0";
pub(super) const PREFIX: &str = "credential.";
pub(super) const ROUTE_AUTH_OBJECT: &str = "models._auth";
const FLAG_ENCRYPTED: u32 = 1;
const FLAG_ROUTE_AUTH_REQUIRED: u32 = 1 << 1;
const ROUTE_AUTH_FLAGS: u32 = FLAG_ENCRYPTED | FLAG_ROUTE_AUTH_REQUIRED;

fn cipher(key: &MasterKey) -> Result<LessSafeKey, &'static str> {
    UnboundKey::new(&AES_256_GCM, &**key)
        .map(LessSafeKey::new)
        .map_err(|_| "invalid master key")
}

fn aad(domain: &[u8], name: &str) -> Aad<Vec<u8>> {
    Aad::from([domain, name.as_bytes()].concat())
}

fn route_auth_key(key: &MasterKey) -> hmac::Key {
    let mut context = Context::new(&SHA256);
    context.update(b"CVCFG-ROUTES-AUTH-KEY-V1\0");
    context.update(&**key);
    let mut derived = Zeroizing::new([0u8; 32]);
    derived.copy_from_slice(context.finish().as_ref());
    hmac::Key::new(hmac::HMAC_SHA256, &*derived)
}

fn route_auth_message(document: &ConfigDocument) -> Vec<u8> {
    let mut message = b"CVCFG-ROUTES-AUTH-V1\0".to_vec();
    for (name, object) in &document.0 {
        if !name.starts_with("models.") || name == ROUTE_AUTH_OBJECT {
            continue;
        }
        message.extend_from_slice(&(name.len() as u32).to_le_bytes());
        message.extend_from_slice(name.as_bytes());
        message.extend_from_slice(&object.schema.to_le_bytes());
        message.extend_from_slice(&object.flags.to_le_bytes());
        message.extend_from_slice(&(object.payload.len() as u32).to_le_bytes());
        message.extend_from_slice(&object.payload);
    }
    message
}

pub(crate) fn authenticate_routes(document: &ConfigDocument, key: &MasterKey) -> ConfigObject {
    let tag = hmac::sign(&route_auth_key(key), &route_auth_message(document));
    ConfigObject {
        schema: 1,
        flags: FLAG_ENCRYPTED,
        payload: tag.as_ref().to_vec(),
    }
}

pub(crate) fn verify_routes(
    document: &ConfigDocument,
    key: &MasterKey,
    required: bool,
) -> Result<(), &'static str> {
    let Some(object) = document.0.get(ROUTE_AUTH_OBJECT) else {
        return if required {
            Err("missing protected route authentication")
        } else {
            Ok(())
        };
    };
    if object.schema != 1 || object.flags != FLAG_ENCRYPTED {
        return Err("unsupported protected route authentication object");
    }
    hmac::verify(
        &route_auth_key(key),
        &route_auth_message(document),
        &object.payload,
    )
    .map_err(|_| "protected route authentication failed")
}

pub(crate) fn encode(
    name: &str,
    credential: &Credential,
    key: &MasterKey,
) -> Result<ConfigObject, &'static str> {
    let (tag, fields): (u8, &[&str]) = match credential {
        Credential::ApiKey { secret } => (1, &[&secret.0]),
        Credential::CodexOAuth {
            access_token,
            account_id,
            refresh: Some(refresh),
        } => (
            2,
            &[
                &refresh.id_token.0,
                &access_token.0,
                &refresh.refresh_token.0,
                account_id,
            ],
        ),
        _ => return Err("missing Codex refresh material"),
    };
    let size = 4 + fields.iter().map(|field| 4 + field.len()).sum::<usize>();
    if size > 16 * 1024 * 1024 - 28 {
        return Err("credential exceeds size limit");
    }
    let mut plaintext = Zeroizing::new(Vec::with_capacity(size));
    plaintext.extend_from_slice(&[tag, 0, 0, 0]);
    for field in fields {
        write_string(&mut plaintext, field).ok_or("credential exceeds size limit")?;
    }
    let mut nonce = [0; 12];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "credential nonce entropy unavailable")?;
    let tag = cipher(key)?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            aad(AAD_DOMAIN_V2, name),
            &mut plaintext,
        )
        .map_err(|_| "credential encryption failed")?;
    let mut payload = nonce.to_vec();
    payload.extend_from_slice(&plaintext);
    payload.extend_from_slice(tag.as_ref());
    Ok(ConfigObject {
        schema: 1,
        flags: ROUTE_AUTH_FLAGS,
        payload,
    })
}

pub(crate) fn decode(
    name: &str,
    object: &ConfigObject,
    key: &MasterKey,
) -> Result<(Credential, bool), &'static str> {
    if object.schema != 1 {
        return Err("unsupported protected credential object");
    }
    let (domain, requires_route_auth) = match object.flags {
        FLAG_ENCRYPTED => (AAD_DOMAIN_V1, false),
        ROUTE_AUTH_FLAGS => (AAD_DOMAIN_V2, true),
        _ => return Err("unsupported protected credential object"),
    };
    let (nonce, ciphertext) = object
        .payload
        .split_first_chunk()
        .ok_or("invalid encrypted credential")?;
    let mut buffer = Zeroizing::new(ciphertext.to_vec());
    let plaintext = cipher(key)?
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            aad(domain, name),
            &mut buffer,
        )
        .map_err(|_| "protected credential authentication failed")?;
    decode_plaintext(plaintext)
        .map(|credential| (credential, requires_route_auth))
        .ok_or("invalid protected credential material")
}

fn decode_plaintext(mut bytes: &[u8]) -> Option<Credential> {
    let credential = match take_array(&mut bytes)? {
        [1, 0, 0, 0] => Credential::ApiKey {
            secret: read_secret(&mut bytes)?,
        },
        [2, 0, 0, 0] => {
            let id_token = read_secret(&mut bytes)?;
            let access_token = read_secret(&mut bytes)?;
            let refresh_token = read_secret(&mut bytes)?;
            let account_id = read_string(&mut bytes)?;
            Credential::CodexOAuth {
                access_token,
                account_id: account_id.into(),
                refresh: Some(CodexRefresh {
                    id_token,
                    refresh_token,
                }),
            }
        }
        _ => return None,
    };
    bytes.is_empty().then_some(credential)
}

fn read_secret(bytes: &mut &[u8]) -> Option<SecretString> {
    SecretString::new(read_string(bytes)?).ok()
}
