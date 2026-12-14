//! Pure Rust llguidance sampler for constrained decoding.
//!
//! Implements a custom `llama_sampler` using the `llguidance` and `toktrie` Rust crates
//! to enforce grammar constraints (JSON schema, regex, Lark, etc.) during token sampling.

use std::ffi::c_void;
use std::sync::Arc;

use llguidance::Matcher;
use toktrie::{ApproximateTokEnv, TokEnv, TokRxInfo, TokTrie};

use crate::model::LlamaModel;
use crate::sampling::LlamaSampler;
use crate::token::LlamaToken;

/// Internal state for the llguidance sampler.
struct LlgContext {
    matcher: Matcher,
}

fn decode_token_piece_with_retry<F>(mut decode: F) -> Vec<u8>
where
    F: FnMut(usize) -> Result<Vec<u8>, crate::TokenToStringError>,
{
    match decode(32) {
        Ok(bytes) => bytes,
        Err(crate::TokenToStringError::InsufficientBufferSpace(required)) => {
            let Ok(size) = usize::try_from(required.saturating_neg()) else {
                return Vec::new();
            };
            if size == 0 {
                return Vec::new();
            }
            decode(size).unwrap_or_default()
        }
        Err(_) => Vec::new(),
    }
}

/// Build a [`toktrie::TokEnv`] from a [`LlamaModel`]'s vocabulary.
///
/// Use this to construct and reuse an `llguidance::ParserFactory` for the model.
/// Building the tokenizer environment walks and detokenizes the entire vocabulary,
/// so callers should do it once per model rather than once per grammar.
///
/// This mirrors the logic in upstream `llguidance.cpp` — for each token:
/// - Try normal detokenize (special=false)
/// - If empty, detokenize with special=true and prefix with 0xFF marker byte
pub fn llguidance_build_tok_env(model: &LlamaModel) -> TokEnv {
    let n_vocab = model.n_vocab().cast_unsigned();
    let tok_eos = {
        let eot = unsafe { koharu_llama_sys::llama_vocab_eot(model.vocab_ptr()) };
        if eot == -1 {
            model.token_eos().0.cast_unsigned()
        } else {
            eot.cast_unsigned()
        }
    };
    let info = TokRxInfo::new(n_vocab, tok_eos);
    let mut eog_tokens = vec![tok_eos];

    let mut words = Vec::with_capacity(n_vocab as usize);
    for i in 0..n_vocab.cast_signed() {
        let token = LlamaToken(i);
        if model.is_eog_token(token) && i.cast_unsigned() != tok_eos {
            eog_tokens.push(i.cast_unsigned());
        }
        let bytes = decode_token_piece_with_retry(|size| {
            model.token_to_piece_bytes(token, size, false, None)
        });
        if bytes.is_empty() {
            let special_bytes = decode_token_piece_with_retry(|size| {
                model.token_to_piece_bytes(token, size, true, None)
            });
            if special_bytes.is_empty() {
                words.push(vec![]);
            } else {
                let mut marked = Vec::with_capacity(special_bytes.len() + 1);
                marked.push(0xFF);
                marked.extend(special_bytes);
                words.push(marked);
            }
        } else {
            words.push(bytes);
        }
    }

    let trie = TokTrie::from(&info, &words).with_eos_tokens(&eog_tokens);
    Arc::new(ApproximateTokEnv::new(trie))
}

// --- extern "C" vtable callbacks ---

unsafe extern "C" fn llg_name(
    _smpl: *const koharu_llama_sys::llama_sampler,
) -> *const std::os::raw::c_char {
    c"llguidance".as_ptr()
}

unsafe extern "C" fn llg_accept(
    smpl: *mut koharu_llama_sys::llama_sampler,
    token: koharu_llama_sys::llama_token,
) {
    let ctx = unsafe { &mut *(*smpl).ctx.cast::<LlgContext>() };
    if ctx.matcher.is_stopped() {
        return;
    }
    let _ = ctx.matcher.consume_token(token.cast_unsigned());
}

unsafe extern "C" fn llg_apply(
    smpl: *mut koharu_llama_sys::llama_sampler,
    cur_p: *mut koharu_llama_sys::llama_token_data_array,
) {
    if smpl.is_null() || cur_p.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(*smpl).ctx.cast::<LlgContext>() };
    let cur_p = unsafe { &mut *cur_p };
    if cur_p.data.is_null() || cur_p.size == 0 {
        return;
    }

    let Ok(mask) = ctx.matcher.compute_mask_or_eos() else {
        return;
    };

    let data = unsafe { std::slice::from_raw_parts_mut(cur_p.data, cur_p.size) };
    let mut modified = false;
    for item in data.iter_mut() {
        if !mask.is_allowed(item.id.cast_unsigned()) {
            item.logit = f32::NEG_INFINITY;
            modified = true;
        }
    }
    if modified {
        cur_p.sorted = false;
    }
}

unsafe extern "C" fn llg_reset(smpl: *mut koharu_llama_sys::llama_sampler) {
    let ctx = unsafe { &mut *(*smpl).ctx.cast::<LlgContext>() };
    let _ = ctx.matcher.reset();
}

unsafe extern "C" fn llg_clone(
    smpl: *const koharu_llama_sys::llama_sampler,
) -> *mut koharu_llama_sys::llama_sampler {
    let ctx = unsafe { &*(*smpl).ctx.cast::<LlgContext>() };
    let new_ctx = Box::new(LlgContext {
        matcher: ctx.matcher.deep_clone(),
    });
    unsafe {
        koharu_llama_sys::llama_sampler_init(
            &raw mut LLG_SAMPLER_I,
            Box::into_raw(new_ctx).cast::<c_void>(),
        )
    }
}

unsafe extern "C" fn llg_free(smpl: *mut koharu_llama_sys::llama_sampler) {
    let ctx_ptr = unsafe { (*smpl).ctx.cast::<LlgContext>() };
    if !ctx_ptr.is_null() {
        drop(unsafe { Box::from_raw(ctx_ptr) });
    }
}

static mut LLG_SAMPLER_I: koharu_llama_sys::llama_sampler_i = koharu_llama_sys::llama_sampler_i {
    name: Some(llg_name),
    accept: Some(llg_accept),
    apply: Some(llg_apply),
    reset: Some(llg_reset),
    clone: Some(llg_clone),
    free: Some(llg_free),
    backend_init: None,
    backend_accept: None,
    backend_apply: None,
    backend_set_input: None,
    backend_reset: None,
    copy_state: None,
};

/// Wrap an already-built [`llguidance::Matcher`] in a llama.cpp sampler.
impl From<Matcher> for LlamaSampler {
    fn from(matcher: Matcher) -> Self {
        let ctx = Box::new(LlgContext { matcher });
        let sampler = unsafe {
            koharu_llama_sys::llama_sampler_init(
                &raw mut LLG_SAMPLER_I,
                Box::into_raw(ctx).cast::<c_void>(),
            )
        };
        LlamaSampler { sampler }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_token_piece_retries_with_larger_buffer_for_long_tokens() {
        let long_token = vec![b'a'; 64];
        let mut sizes = Vec::new();
        let decoded = decode_token_piece_with_retry(|size| {
            sizes.push(size);
            if size < long_token.len() {
                Err(crate::TokenToStringError::InsufficientBufferSpace(
                    -(long_token.len() as i32),
                ))
            } else {
                Ok(long_token.clone())
            }
        });
        assert_eq!(sizes, vec![32, 64]);
        assert_eq!(decoded, long_token);
    }

    #[test]
    fn llg_apply_marks_candidates_unsorted_after_masking_logits() {
        let info = TokRxInfo::new(3, 2);
        let words = vec![b"a".to_vec(), b"b".to_vec(), Vec::new()];
        let trie = TokTrie::from(&info, &words).with_eos_tokens(&[2]);
        let tok_env: TokEnv = Arc::new(ApproximateTokEnv::new(trie));
        let factory = llguidance::ParserFactory::new_simple(&tok_env).unwrap();
        let grammar = llguidance::api::TopLevelGrammar::from_tagged_str("regex", "^b$").unwrap();
        let parser = factory.create_parser(grammar).unwrap();
        let mut ctx = Box::new(LlgContext {
            matcher: Matcher::new(Ok(parser)),
        });
        let mut sampler = koharu_llama_sys::llama_sampler {
            iface: &raw mut LLG_SAMPLER_I,
            ctx: (&raw mut *ctx).cast::<c_void>(),
        };

        let mut candidates = [
            koharu_llama_sys::llama_token_data {
                id: 0,
                logit: 10.0,
                p: 0.0,
            },
            koharu_llama_sys::llama_token_data {
                id: 1,
                logit: 5.0,
                p: 0.0,
            },
            koharu_llama_sys::llama_token_data {
                id: 2,
                logit: 1.0,
                p: 0.0,
            },
        ];
        let mut array = koharu_llama_sys::llama_token_data_array {
            data: candidates.as_mut_ptr(),
            size: candidates.len(),
            selected: -1,
            sorted: true,
        };

        unsafe { llg_apply(&raw mut sampler, &raw mut array) };

        assert!(candidates[0].logit.is_infinite() && candidates[0].logit.is_sign_negative());
        assert_eq!(candidates[1].logit, 5.0);
        assert!(!array.sorted);
    }
}
