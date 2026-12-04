/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use proc_macro::TokenStream;
use quote::quote_spanned;
use syn::ext::IdentExt;
use syn::spanned::Spanned;

pub(crate) fn root(attr: TokenStream, input: TokenStream) -> TokenStream {
    match global_root_impl(attr.into(), input.into()) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn global_root_impl(
    attr: proc_macro2::TokenStream,
    input: proc_macro2::TokenStream,
) -> syn::Result<proc_macro2::TokenStream> {
    if !attr.is_empty() {
        return Err(syn::Error::new_spanned(
            attr,
            "root does not accept arguments",
        ));
    }
    let item_static: syn::ItemStatic = syn::parse2(input)?;
    let name = &item_static.ident;
    let runtime = crate::runtime_path();
    // The enclosing const hides this helper from callers; avoid shadowing the
    // one caller item that must still be visible within the helper itself.
    let helper = if name.unraw() == "register_allocative_root" {
        syn::Ident::new("register_allocative_root_impl", name.span())
    } else {
        syn::Ident::new("register_allocative_root", name.span())
    };

    Ok(quote_spanned! {item_static.span()=>
        #item_static

        const _: () = {
            #[#runtime::__macro_refs::ctor::ctor(
                unsafe, crate_path = #runtime::__macro_refs::ctor
            )]
            fn #helper() {
                #runtime::register_root(&#name);
            }
        };
    })
}
