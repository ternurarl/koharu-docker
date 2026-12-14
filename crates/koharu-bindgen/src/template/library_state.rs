/// Fills every library slot an earlier lookup left empty, retrying the loads
/// that failed.
///
/// The slots are kept in mutable state instead of a `OnceLock` because one
/// dynamic library can be unavailable while another is being brought into the
/// process: llama.cpp's `mtmd` depends on the `llama` library, and a caller can
/// reach a `mtmd` symbol before `llama` is on the search path. A `OnceLock`
/// would freeze the partial result of that first attempt and never retry the
/// library that was not ready yet.
///
/// `slots` is allocated once, from the length of `library_names`, and only the
/// empty entries are opened on a later call, so a library that did load is
/// never opened twice.
fn __koharu_bindgen_fill_missing<Handle, Error>(
    slots: &mut ::std::vec::Vec<::std::option::Option<Handle>>,
    library_names: &[&str],
    mut open: impl FnMut(&str) -> ::std::result::Result<Handle, Error>,
) -> ::std::vec::Vec<::std::string::String>
where
    Error: ::std::fmt::Display,
{
    slots.resize_with(library_names.len(), || ::std::option::Option::None);

    let mut errors = ::std::vec::Vec::new();
    for (library_name, slot) in library_names.iter().zip(slots.iter_mut()) {
        if slot.is_some() {
            continue;
        }
        match open(library_name) {
            ::std::result::Result::Ok(handle) => *slot = ::std::option::Option::Some(handle),
            ::std::result::Result::Err(error) => {
                errors.push(::std::format!("{library_name}: {error}"));
            }
        }
    }
    errors
}
