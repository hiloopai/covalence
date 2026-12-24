//! Web streams and JavaScript options for the shared block client.

use covalence_cas_client::{
    BlockWalk, ChunkedFile, FactCache, VerifiedCas, WalkError, aget_drisl, file,
};
use covalence_cas_trait::{AsyncPutDrisl, Cas as _};
use covalence_lib_dasl::DecodeProfile;
use futures_util::stream::try_unfold;
use js_sys::Uint8Array;
use wasm_bindgen::{JsCast, prelude::*};
use web_sys::ReadableStream;

use crate::{
    Cas, cache, dasl,
    errors::{self, Code},
    key, stream, whole,
};

fn count(options: &JsValue, name: &str) -> Result<u64, JsValue> {
    integer(dasl::get(options, name)?, name)
}

fn integer(value: JsValue, name: &str) -> Result<u64, JsValue> {
    value
        .as_f64()
        .and_then(whole)
        .ok_or_else(|| errors::invalid(&format!("expected a nonnegative safe integer for {name}")))
}

fn file_error(error: file::Error) -> JsValue {
    let code = match error {
        file::Error::Cas { source } => return errors::cas(source),
        file::Error::Io { source } => return errors::stream(&source, Code::Io),
        file::Error::Missing { .. } => Code::Store,
        file::Error::Invalid { .. } => Code::Invalid,
        _ => Code::Integrity,
    };
    errors::error(code, &error.to_string(), None)
}

fn walk_error(error: WalkError) -> JsValue {
    let code = match error {
        WalkError::Cas { source } => return errors::cas(source),
        WalkError::Missing { .. } => Code::Store,
        WalkError::BlockLimit | WalkError::ByteLimit | WalkError::InvalidLink => Code::Invalid,
        _ => Code::Integrity,
    };
    errors::error(code, &error.to_string(), None)
}

#[wasm_bindgen]
impl Cas {
    /// Return a client with a fresh private block cache and optional TTL in seconds.
    ///
    /// Hits reuse verified bytes but bypass current host permissions and availability.
    /// Use the original client to require a fresh upstream read.
    #[wasm_bindgen(js_name = withCache)]
    pub fn with_cache(
        &self,
        #[wasm_bindgen(unchecked_param_type = "number")] budget: JsValue,
        #[wasm_bindgen(unchecked_optional_param_type = "number")] ttl: Option<JsValue>,
    ) -> Result<Cas, JsValue> {
        let origin = self.origin.clone();
        let blocks = VerifiedCas::new(origin.clone())
            .with_cache(FactCache(cache::memory(budget, ttl)?))
            .into_dyn();
        Ok(Cas { origin, blocks })
    }

    /// Store a file of known size and SHA-256 and return its DRISL manifest CID.
    ///
    /// Set `recordBlockSize` to write a fixed-layout v2 manifest instead of v1.
    /// A failure can leave unreferenced blocks. The manifest is stored last.
    #[wasm_bindgen(js_name = putFile)]
    pub async fn put_file(
        &self,
        #[wasm_bindgen(unchecked_param_type = "ReadableStream<Uint8Array>")] body: ReadableStream,
        #[wasm_bindgen(
            unchecked_param_type = "{size: number, sha256: Uint8Array, blockSize?: number, recordBlockSize?: boolean}"
        )]
        options: JsValue,
    ) -> Result<String, JsValue> {
        let size = count(&options, "size")?;
        let block_size = dasl::limit(&options, "blockSize", ChunkedFile::MAX_BLOCK_SIZE)?;
        let record = dasl::option(&options, "recordBlockSize")?
            .unwrap_or(JsValue::FALSE)
            .as_bool()
            .ok_or_else(|| errors::invalid("expected a boolean for recordBlockSize"))?;
        let hash = dasl::get(&options, "sha256")?;
        let mut sha256 = [0; 32];
        hash.dyn_ref::<Uint8Array>()
            .filter(|data| data.length() == sha256.len() as u32)
            .ok_or_else(|| errors::invalid("expected a 32-byte SHA-256 digest"))?
            .copy_to(&mut sha256);
        let body = stream::from_js(body).map_err(|_| errors::invalid("the body is locked"))?;
        let file = ChunkedFile::astore(&self.blocks, body, size, sha256, block_size)
            .await
            .map_err(file_error)?;
        let file = if record {
            file.with_block_size(block_size).map_err(file_error)?
        } else {
            file
        };
        let bytes = file
            .to_value()
            .encode()
            .map_err(|e| errors::cas(e.into()))?;
        let cid = self
            .blocks
            .aput_bdasl(bytes.into())
            .await
            .map_err(errors::cas)?;
        Ok(cid.to_string())
    }

    async fn manifest(&self, cid: &str) -> Result<Option<ChunkedFile>, JsValue> {
        aget_drisl(&self.blocks, key(cid)?, DecodeProfile::Bdasl)
            .await
            .map_err(errors::cas)?
            .map(ChunkedFile::from_value)
            .transpose()
            .map_err(|e| errors::error(Code::Integrity, &e.to_string(), None))
    }

    /// Read `[start, end)` or return null for a missing manifest.
    ///
    /// Checks block CIDs and lengths, not SHA-256. A v1 file needs a scan
    /// from the beginning. Throws `invalid` unless 0 <= start <= end <= size.
    #[wasm_bindgen(js_name = getFileRange, unchecked_return_type = "Uint8Array | null")]
    pub async fn get_file_range(
        &self,
        cid: String,
        #[wasm_bindgen(unchecked_param_type = "number")] start: JsValue,
        #[wasm_bindgen(unchecked_param_type = "number")] end: JsValue,
    ) -> Result<JsValue, JsValue> {
        let start = integer(start, "start")?;
        let end = integer(end, "end")?;
        let Some(file) = self.manifest(&cid).await? else {
            return Ok(JsValue::NULL);
        };
        let data = file
            .read_range_async(&self.blocks, start, end)
            .await
            .map_err(file_error)?;
        Ok(Uint8Array::from(data.as_ref()).into())
    }

    /// Stream verified file blocks, or return null if the manifest is missing.
    ///
    /// `blockSize` is null for v1. Read to the end to check the file length and SHA-256.
    #[wasm_bindgen(js_name = getFile, unchecked_return_type = "(SizedStream & {blockSize: number | null}) | null")]
    pub async fn get_file(&self, cid: String) -> Result<JsValue, JsValue> {
        let Some(file) = self.manifest(&cid).await? else {
            return Ok(JsValue::NULL);
        };
        let size = file.size();
        let block_size = file
            .block_size()
            .map_or(JsValue::NULL, |n| crate::number(n as u64));
        let chunks = try_unfold(
            (file.reader(), self.blocks.clone()),
            |(mut reader, store)| async move {
                let next = reader.anext_block(&store).await.map_err(file_error)?;
                Ok(next.map(|data| (Uint8Array::from(data.as_ref()).into(), (reader, store))))
            },
        );
        let body = wasm_streams::ReadableStream::from_stream(chunks).into_raw();
        Ok(dasl::object([
            ("size", crate::number(size)),
            ("blockSize", block_size),
            ("body", body.into()),
        ])
        .into())
    }

    /// Stream each reachable CID and its verified bytes once, breadth-first.
    ///
    /// The block limit includes pending links. A whole block may be fetched
    /// before it is checked against the remaining byte limit.
    #[wasm_bindgen(js_name = walkBlocks, unchecked_return_type = "ReadableStream<{cid: string, bytes: Uint8Array}>")]
    pub fn walk_blocks(
        &self,
        #[wasm_bindgen(unchecked_param_type = "string[]")] roots: JsValue,
        #[wasm_bindgen(unchecked_param_type = "{maxBlocks: number, maxBytes: number}")]
        limits: JsValue,
    ) -> Result<ReadableStream, JsValue> {
        let limit = usize::try_from(count(&limits, "maxBlocks")?)
            .map_err(|_| errors::invalid("maxBlocks exceeds 32 bits"))?;
        let mut walk = BlockWalk::new(limit, count(&limits, "maxBytes")?);
        for root in dasl::array(&roots)?.iter() {
            let cid = root
                .as_string()
                .ok_or_else(|| errors::invalid("expected a CID"))?;
            walk.add_root(key(&cid)?).map_err(walk_error)?;
        }
        let records = try_unfold(
            (walk, self.blocks.clone()),
            |(mut walk, store)| async move {
                let next = walk.anext(&store).await.map_err(walk_error)?;
                Ok(next.map(|(cid, bytes)| {
                    let pair = dasl::object([
                        ("cid", cid.to_string().into()),
                        ("bytes", Uint8Array::from(bytes.as_ref()).into()),
                    ]);
                    (pair.into(), (walk, store))
                }))
            },
        );
        Ok(wasm_streams::ReadableStream::from_stream(records).into_raw())
    }
}
