//! 企业级信封加密模块 (Envelope Encryption)
//!
//! 架构设计:
//!   KEK (Key Encryption Key) — 主密钥，仅用于加密 DEK，由 KMS 管理
//!   DEK (Data Encryption Key) — 数据密钥，每条记录独立生成，加密后与密文同存储
//!
//! 存储格式 (base64 编码):
//!   version[1] | kek_version[1] | encrypted_dek_len[2] | encrypted_dek[N] | nonce[12] | ciphertext[M]
//!
//! 安全特性:
//!   - HKDF-SHA256 从原始密钥材料派生 KEK（而非直接截取）
//!   - 每条记录独立 DEK，密钥隔离
//!   - KEK 版本管理，支持密钥轮换
//!   - 向后兼容旧格式（v0 = 直接 AES-256-GCM）

use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use aes_gcm::aead::Aead;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hkdf::Hkdf;
use rand::RngCore;
use sha2::Sha256;
use std::sync::Arc;
use tracing::{info, warn};
use zeroize::Zeroize;

/// 当前加密方案版本
const ENVELOPE_VERSION: u8 = 1;

/// 旧版直接加密标识（向后兼容）
const LEGACY_VERSION: u8 = 0;

/// KEK 版本（从 1 开始，轮换时递增）
pub type KekVersion = u8;

/// HKDF info 前缀，用于从原始密钥派生 KEK
const KEK_HKDF_INFO: &[u8] = b"suflow-api-kek-v1";

// ── KMS 抽象 ──

/// KMS 特征：密钥管理服务抽象
/// 实现 LocalKms 用于本地部署，未来可扩展 AwsKms / VaultKms
pub trait Kms: Send + Sync {
    /// 用当前 KEK 加密 DEK，返回 (kek_version, encrypted_dek)
    fn encrypt_dek(&self, dek: &[u8; 32]) -> Result<(KekVersion, Vec<u8>), String>;

    /// 用指定版本的 KEK 解密 DEK
    fn decrypt_dek(&self, kek_version: KekVersion, encrypted_dek: &[u8]) -> Result<[u8; 32], String>;

    /// 当前 KEK 版本
    fn current_kek_version(&self) -> KekVersion;

    /// 获取 KMS 类型标识（用于日志和监控）
    fn kms_type(&self) -> &str;
}

// ── LocalKMS ──

/// 本地 KMS 实现：使用 HKDF 从主密钥派生 KEK
/// 支持密钥轮换：master_key 变更后 kek_version 递增
pub struct LocalKms {
    /// 当前 KEK 版本
    current_version: KekVersion,
    /// KEK 密钥材料（HKDF 派生后的 32 字节）
    kek: [u8; 32],
    /// 历史版本的 KEK（用于解密旧数据）
    historical_keks: Vec<(KekVersion, [u8; 32])>,
}

impl LocalKms {
    /// 从原始主密钥材料创建 LocalKms
    /// 使用 HKDF-SHA256 派生真正的 KEK，而非直接使用原始密钥
    pub fn new(master_key: &str) -> Result<Self, String> {
        let (_version, kek) = derive_kek(master_key, 1)?;
        Ok(Self {
            current_version: 1,
            kek,
            historical_keks: Vec::new(),
        })
    }

    /// 从主密钥 + 指定版本创建（用于轮换场景）
    pub fn with_version(master_key: &str, version: KekVersion) -> Result<Self, String> {
        let (_, kek) = derive_kek(master_key, version)?;
        Ok(Self {
            current_version: version,
            kek,
            historical_keks: Vec::new(),
        })
    }

    /// 添加历史 KEK（用于解密旧版本加密的数据）
    pub fn add_historical_kek(&mut self, version: KekVersion, master_key: &str) -> Result<(), String> {
        let (_, kek) = derive_kek(master_key, version)?;
        self.historical_keks.push((version, kek));
        Ok(())
    }

    /// 轮换到新主密钥
    /// 旧 KEK 会被保留在历史列表中，用于解密旧数据
    pub fn rotate(&mut self, new_master_key: &str) -> Result<KekVersion, String> {
        let old_version = self.current_version;
        let old_kek = self.kek;

        let new_version = old_version + 1;
        let (_, new_kek) = derive_kek(new_master_key, new_version)?;

        self.historical_keks.push((old_version, old_kek));
        self.current_version = new_version;
        self.kek = new_kek;

        info!(
            old_version = old_version,
            new_version = new_version,
            "KEK rotated successfully"
        );

        Ok(new_version)
    }

    /// 获取指定版本的 KEK
    fn get_kek(&self, version: KekVersion) -> Result<[u8; 32], String> {
        if version == self.current_version {
            return Ok(self.kek);
        }
        self.historical_keks
            .iter()
            .find(|(v, _)| *v == version)
            .map(|(_, k)| *k)
            .ok_or_else(|| format!("KEK version {} not found", version))
    }
}

impl Kms for LocalKms {
    fn encrypt_dek(&self, dek: &[u8; 32]) -> Result<(KekVersion, Vec<u8>), String> {
        let kek = self.get_kek(self.current_version)?;
        let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| e.to_string())?;

        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher.encrypt(nonce, dek.as_ref()).map_err(|e| e.to_string())?;

        // encrypted_dek = nonce[12] + ciphertext
        let mut result = Vec::with_capacity(12 + ciphertext.len());
        result.extend_from_slice(&nonce_bytes);
        result.extend_from_slice(&ciphertext);

        Ok((self.current_version, result))
    }

    fn decrypt_dek(&self, kek_version: KekVersion, encrypted_dek: &[u8]) -> Result<[u8; 32], String> {
        if encrypted_dek.len() < 13 {
            return Err("invalid encrypted DEK: too short".into());
        }

        let kek = self.get_kek(kek_version)?;
        let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| e.to_string())?;

        let (nonce_bytes, ciphertext) = encrypted_dek.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);

        let plaintext = cipher.decrypt(nonce, ciphertext).map_err(|_e| {
            warn!(kek_version, "DEK decryption failed - possible key mismatch");
            "DEK decryption failed".to_string()
        })?;

        if plaintext.len() != 32 {
            return Err("DEK length mismatch".into());
        }

        let mut dek = [0u8; 32];
        dek.copy_from_slice(&plaintext);
        Ok(dek)
    }

    fn current_kek_version(&self) -> KekVersion {
        self.current_version
    }

    fn kms_type(&self) -> &str {
        "local"
    }
}

// ── HKDF 密钥派生 ──

/// 使用 HKDF-SHA256 从主密钥材料派生 KEK
/// info 中包含版本号，确保不同版本的 KEK 不同
fn derive_kek(master_key: &str, version: KekVersion) -> Result<(KekVersion, [u8; 32]), String> {
    let mut info = KEK_HKDF_INFO.to_vec();
    info.push(version);

    let hkdf = Hkdf::<Sha256>::new(Some(&info), master_key.as_bytes());

    let mut kek = [0u8; 32];
    hkdf.expand(b"suflow-api-kek-32bytes", &mut kek)
        .map_err(|e| format!("HKDF expand failed: {}", e))?;

    Ok((version, kek))
}

// ── 信封加密核心 ──

/// 信封加密引擎
#[derive(Clone)]
pub struct EnvelopeCrypto {
    kms: Arc<dyn Kms>,
}

impl EnvelopeCrypto {
    pub fn new(kms: Arc<dyn Kms>) -> Self {
        info!(kms_type = kms.kms_type(), kek_version = kms.current_kek_version(), "EnvelopeCrypto initialized");
        Self { kms }
    }

    /// 信封加密：生成随机 DEK → 用 DEK 加密数据 → 用 KEK 加密 DEK
    /// 返回 base64 编码的封装数据
    pub fn encrypt(&self, plaintext: &str) -> Result<String, String> {
        // 1. 生成随机 DEK
        let mut dek = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut dek);

        // 2. 用 KEK 加密 DEK
        let (kek_version, encrypted_dek) = self.kms.encrypt_dek(&dek)?;

        // 3. 用 DEK 加密明文
        let cipher = Aes256Gcm::new_from_slice(&dek).map_err(|e| e.to_string())?;
        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher.encrypt(nonce, plaintext.as_bytes()).map_err(|e| e.to_string())?;

        // 4. 组装: version[1] | kek_version[1] | edek_len[2] | edek[N] | nonce[12] | ciphertext[M]
        let edek_len = encrypted_dek.len() as u16;
        let mut combined = Vec::with_capacity(4 + encrypted_dek.len() + 12 + ciphertext.len());
        combined.push(ENVELOPE_VERSION);
        combined.push(kek_version);
        combined.extend_from_slice(&edek_len.to_be_bytes());
        combined.extend_from_slice(&encrypted_dek);
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ciphertext);

        // 安全清除 DEK
        let mut dek_zero = dek;
        dek_zero.zeroize();

        Ok(BASE64.encode(&combined))
    }

    /// 信封解密：解析封装数据 → 用 KEK 解密 DEK → 用 DEK 解密密文
    /// 同时兼容旧版直接 AES-256-GCM 格式
    pub fn decrypt(&self, encoded: &str, legacy_key: Option<&[u8; 32]>) -> Result<String, String> {
        let combined = BASE64.decode(encoded).map_err(|e| format!("base64 decode failed: {}", e))?;

        if combined.is_empty() {
            return Err("empty ciphertext".into());
        }

        let version = combined[0];

        match version {
            ENVELOPE_VERSION => self.decrypt_envelope(&combined[1..]),
            LEGACY_VERSION => {
                // 旧版格式: version[1] 已消费，剩余为 nonce[12] + ciphertext
                warn!("Decrypting legacy v0 format, consider rotating to envelope encryption");
                self.decrypt_legacy(&combined[1..], legacy_key)
            }
            _ => {
                // 可能是旧版格式（没有版本前缀），尝试旧版解密
                self.decrypt_legacy(&combined, legacy_key)
            }
        }
    }

    /// 信封格式解密
    fn decrypt_envelope(&self, data: &[u8]) -> Result<String, String> {
        // kek_version[1] | edek_len[2] | edek[N] | nonce[12] | ciphertext[M]
        if data.len() < 4 {
            return Err("envelope data too short".into());
        }

        let kek_version = data[0];
        let edek_len = u16::from_be_bytes([data[1], data[2]]) as usize;
        let data = &data[3..];

        if data.len() < edek_len + 12 + 1 {
            return Err("envelope data truncated".into());
        }

        let (encrypted_dek, rest) = data.split_at(edek_len);
        let (nonce_bytes, ciphertext) = rest.split_at(12);

        // 1. 用 KEK 解密 DEK
        let dek = self.kms.decrypt_dek(kek_version, encrypted_dek)?;

        // 2. 用 DEK 解密密文
        let cipher = Aes256Gcm::new_from_slice(&dek).map_err(|e| e.to_string())?;
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = cipher.decrypt(nonce, ciphertext).map_err(|_e| {
            warn!(kek_version, "Data decryption failed");
            "data decryption failed".to_string()
        })?;

        String::from_utf8(plaintext).map_err(|e| format!("UTF-8 decode failed: {}", e))
    }

    /// 旧版直接 AES-256-GCM 解密（向后兼容）
    fn decrypt_legacy(&self, data: &[u8], legacy_key: Option<&[u8; 32]>) -> Result<String, String> {
        let key = legacy_key.ok_or("legacy key required for v0 decryption")?;

        if data.len() < 13 {
            return Err("legacy ciphertext too short".into());
        }

        let (nonce_bytes, ciphertext) = data.split_at(12);
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = cipher.decrypt(nonce, ciphertext).map_err(|e| e.to_string())?;

        String::from_utf8(plaintext).map_err(|e| format!("UTF-8 decode failed: {}", e))
    }

    /// 检查加密数据是否为信封格式
    pub fn is_envelope_format(encoded: &str) -> bool {
        if let Ok(combined) = BASE64.decode(encoded) {
            !combined.is_empty() && combined[0] == ENVELOPE_VERSION
        } else {
            false
        }
    }

    /// 检查加密数据是否为旧版格式
    pub fn is_legacy_format(encoded: &str) -> bool {
        if let Ok(combined) = BASE64.decode(encoded) {
            !combined.is_empty() && combined[0] != ENVELOPE_VERSION
        } else {
            false
        }
    }

    /// 获取加密数据的 KEK 版本（仅信封格式）
    pub fn get_kek_version(encoded: &str) -> Option<KekVersion> {
        let combined = BASE64.decode(encoded).ok()?;
        if combined.len() >= 2 && combined[0] == ENVELOPE_VERSION {
            Some(combined[1])
        } else {
            None
        }
    }

    /// 重新加密：将旧版数据迁移到信封格式
    pub fn re_encrypt(&self, encoded: &str, legacy_key: &[u8; 32]) -> Result<String, String> {
        let plaintext = self.decrypt(encoded, Some(legacy_key))?;
        self.encrypt(&plaintext)
    }

    /// 获取当前 KEK 版本
    pub fn kms_current_kek_version(&self) -> KekVersion {
        self.kms.current_kek_version()
    }

    /// 获取 KMS 类型标识
    pub fn kms_type(&self) -> &str {
        self.kms.kms_type()
    }
}

// ── 便捷函数（保持与旧 crypto.rs 兼容的接口） ──

/// 旧版直接 AES-256-GCM 加密（仅用于迁移和测试）
pub fn encrypt_legacy(plaintext: &str, key: &[u8; 32]) -> Result<String, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut nonce_bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher.encrypt(nonce, plaintext.as_bytes()).map_err(|e| e.to_string())?;
    let mut combined = Vec::with_capacity(12 + ciphertext.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ciphertext);
    Ok(BASE64.encode(&combined))
}

/// 旧版直接 AES-256-GCM 解密（仅用于迁移和测试）
pub fn decrypt_legacy(plaintext: &str, key: &[u8; 32]) -> Result<String, String> {
    let combined = BASE64.decode(plaintext).map_err(|e| e.to_string())?;
    if combined.len() < 13 { return Err("invalid ciphertext".into()); }
    let (nonce_bytes, ciphertext) = combined.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher.decrypt(nonce, ciphertext).map_err(|e| e.to_string())?;
    String::from_utf8(plaintext).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_envelope_encrypt_decrypt() {
        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);

        let plaintext = "sk-proj-abc123secretkey456";
        let encrypted = crypto.encrypt(plaintext).unwrap();
        let decrypted = crypto.decrypt(&encrypted, None).unwrap();

        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_envelope_format_detection() {
        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);

        let encrypted = crypto.encrypt("test").unwrap();
        assert!(EnvelopeCrypto::is_envelope_format(&encrypted));
        assert!(!EnvelopeCrypto::is_legacy_format(&encrypted));
    }

    #[test]
    fn test_kek_version_in_ciphertext() {
        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);

        let encrypted = crypto.encrypt("test").unwrap();
        let version = EnvelopeCrypto::get_kek_version(&encrypted);
        assert_eq!(version, Some(1));
    }

    #[test]
    fn test_legacy_compatibility() {
        let legacy_key = [0x42u8; 32];
        let plaintext = "old-format-secret";

        // 用旧版加密
        let legacy_encrypted = encrypt_legacy(plaintext, &legacy_key).unwrap();

        // 用信封引擎解密（传入 legacy_key）
        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);
        let decrypted = crypto.decrypt(&legacy_encrypted, Some(&legacy_key)).unwrap();

        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_re_encrypt_migration() {
        let legacy_key = [0x42u8; 32];
        let plaintext = "migrate-this-secret";

        let legacy_encrypted = encrypt_legacy(plaintext, &legacy_key).unwrap();

        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);

        let re_encrypted = crypto.re_encrypt(&legacy_encrypted, &legacy_key).unwrap();
        assert!(EnvelopeCrypto::is_envelope_format(&re_encrypted));

        let decrypted = crypto.decrypt(&re_encrypted, None).unwrap();
        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_kek_rotation() {
        let mut kms = LocalKms::new("old-master-key-32-bytes-long!!").unwrap();
        let crypto = EnvelopeCrypto::new(Arc::new(kms.clone()));

        // 用旧 KEK 加密
        let encrypted = crypto.encrypt("rotation-test").unwrap();
        assert_eq!(EnvelopeCrypto::get_kek_version(&encrypted), Some(1));

        // 轮换 KEK
        let new_version = kms.rotate("new-master-key-32-bytes-long!!").unwrap();
        assert_eq!(new_version, 2);

        let crypto_v2 = EnvelopeCrypto::new(Arc::new(kms));
        // 旧数据仍可解密
        let decrypted = crypto_v2.decrypt(&encrypted, None).unwrap();
        assert_eq!("rotation-test", decrypted);

        // 新加密使用新 KEK 版本
        let encrypted_v2 = crypto_v2.encrypt("new-data").unwrap();
        assert_eq!(EnvelopeCrypto::get_kek_version(&encrypted_v2), Some(2));
    }

    #[test]
    fn test_hkdf_derivation_deterministic() {
        let (v1_a, kek_a) = derive_kek("same-key", 1).unwrap();
        let (v1_b, kek_b) = derive_kek("same-key", 1).unwrap();
        assert_eq!(v1_a, v1_b);
        assert_eq!(kek_a, kek_b);

        // 不同版本产生不同 KEK
        let (_, kek_v2) = derive_kek("same-key", 2).unwrap();
        assert_ne!(kek_a, kek_v2);
    }

    #[test]
    fn test_different_dek_per_record() {
        let kms = Arc::new(LocalKms::new("test-master-key-32-bytes-long!!").unwrap());
        let crypto = EnvelopeCrypto::new(kms);

        let enc1 = crypto.encrypt("same-plaintext").unwrap();
        let enc2 = crypto.encrypt("same-plaintext").unwrap();

        // 相同明文产生不同密文（因为 DEK 和 nonce 都不同）
        assert_ne!(enc1, enc2);
    }
}
