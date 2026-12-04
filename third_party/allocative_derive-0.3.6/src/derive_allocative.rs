/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::collections::HashSet;

use proc_macro2::Ident;
use proc_macro2::Span;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use quote::ToTokens;
use quote::quote;
use syn::Attribute;
use syn::Data;
use syn::DeriveInput;
use syn::Fields;
use syn::Generics;
use syn::Index;
use syn::Lifetime;
use syn::LitStr;
use syn::Member;
use syn::Path;
use syn::Token;
use syn::TypeParamBound;
use syn::parse::ParseStream;

const fn hash(s: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    let mut i = 0;
    while i < s.len() {
        let b = s.as_bytes()[i];
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
        i += 1;
    }
    hash
}

pub(crate) fn derive_allocative(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    match derive_allocative_impl(input.into()) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn impl_generics(
    generics: &Generics,
    attrs: &AllocativeAttrs,
    runtime: &Path,
) -> syn::Result<Generics> {
    if let Some(bound) = &attrs.bound
        && !bound.value().is_empty()
    {
        // A nonempty override is the entire impl parameter list, not a where clause.
        return bound.parse_with(|input: ParseStream| {
            Ok(Generics {
                lt_token: Some(Default::default()),
                params: input.parse_terminated(|input| input.parse(), Token![,])?,
                gt_token: Some(Default::default()),
                where_clause: None,
            })
        });
    }

    let mut generics = generics.clone();
    if attrs.bound.is_none() && !attrs.skip && generics.type_params().next().is_some() {
        let bound: TypeParamBound = syn::parse_quote!(#runtime::Allocative);
        for param in generics.type_params_mut() {
            param.bounds.push(bound.clone());
        }
    }
    Ok(generics)
}

fn fresh_lifetime(base: &str, generics: &Generics) -> Lifetime {
    let mut name = base.to_owned();
    while generics
        .lifetimes()
        .any(|param| param.lifetime.ident == name)
    {
        name.push('_');
    }
    Lifetime::new(&format!("'{name}"), Span::mixed_site())
}

#[derive(Default)]
struct LocalNames {
    used: HashSet<String>,
    fields: BTreeMap<usize, Ident>,
}

impl LocalNames {
    fn reserve(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => self.reserve(group.stream()),
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    let name = name.strip_prefix("r#").unwrap_or(&name);
                    if name.starts_with("__allocative_") {
                        self.used.insert(name.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    fn fresh(&mut self, mut name: String) -> Ident {
        while self.used.contains(&name) {
            name.push('_');
        }
        self.used.insert(name.clone());
        Ident::new(&name, Span::mixed_site())
    }

    fn field(&mut self, index: usize) -> Ident {
        if let Some(alias) = self.fields.get(&index) {
            return alias.clone();
        }
        let alias = self.fresh(format!("__allocative_field_{index}"));
        self.fields.insert(index, alias.clone());
        alias
    }
}

fn derive_allocative_impl(input: TokenStream) -> syn::Result<TokenStream> {
    let mut names = LocalNames::default();
    names.reserve(input.clone());
    let input: DeriveInput = syn::parse2(input)?;
    let name = &input.ident;
    let (_, type_generics, where_clause) = input.generics.split_for_impl();
    let runtime = crate::runtime_path();

    let attrs = extract_attrs(&input.attrs, Placement::Type)?;
    let generics = impl_generics(&input.generics, &attrs, &runtime)?;
    let (impl_generics, _, _) = generics.split_for_impl();
    if attrs.bound.is_some() {
        names.reserve(impl_generics.to_token_stream());
    }
    let a = fresh_lifetime("allocative_a", &generics);
    let b = fresh_lifetime("allocative_b", &generics);
    let visitor = names.fresh("__allocative_visitor".into());

    let body = gen_visit_body(&input.data, attrs.skip, &runtime, &visitor, &mut names)?;
    let aliases = names.fields.values();

    Ok(quote! {
        const _: () = {
            // Mixed-site hygiene protects locals, but Rust still looks up
            // constants/statics when resolving a pattern. Shadow those in
            // this private scope with functions (which are not patterns).
            fn #visitor() {}
            #(fn #aliases() {})*

            #[automatically_derived]
            impl #impl_generics #runtime::Allocative for #name #type_generics #where_clause {
                #[allow(unused, warnings)]
                fn visit<#a, #b: #a>(&self, #visitor: &#a mut #runtime::Visitor<#b>) {
                    let mut #visitor = #visitor.enter_self::<Self>(self);
                    #body
                    #visitor.exit();
                }
            }
        };
    })
}

fn gen_visit_body(
    data: &Data,
    skip: bool,
    runtime: &Path,
    visitor: &Ident,
    names: &mut LocalNames,
) -> syn::Result<TokenStream> {
    match data {
        Data::Struct(data) => Ok(gen_fields(&data.fields, skip, runtime, visitor, None)?.1),
        Data::Union(data) if skip => {
            for field in &data.fields.named {
                extract_attrs(&field.attrs, Placement::Field)?;
            }
            Ok(TokenStream::new())
        }
        Data::Union(data) => Err(syn::Error::new_spanned(
            data.union_token,
            "unions are not supported",
        )),
        Data::Enum(data) => {
            let mut cases = TokenStream::new();
            for variant in &data.variants {
                let attrs = extract_attrs(&variant.attrs, Placement::Variant)?;
                let (pattern, visits) = gen_fields(
                    &variant.fields,
                    skip || attrs.skip,
                    runtime,
                    visitor,
                    Some(names),
                )?;
                if skip {
                    continue;
                }
                let name = &variant.ident;
                if let Fields::Unit = variant.fields {
                    cases.extend(quote!(Self::#name => {},));
                } else {
                    let key = allocative_key(runtime, &name.to_string());
                    cases.extend(quote! {
                        Self::#name #pattern => {
                            let mut #visitor = #visitor.enter(#key, ::core::mem::size_of::<Self>());
                            #visits
                            #visitor.exit();
                        },
                    });
                }
            }
            // An empty enum still cannot be matched exhaustively through &Self.
            if cases.is_empty() {
                Ok(TokenStream::new())
            } else {
                Ok(quote!(match self { #cases }))
            }
        }
    }
}

fn allocative_key(runtime: &Path, s: &str) -> TokenStream {
    // Compile hash at proc macro time, otherwise it will have to be computed by MIRI.
    let hash = hash(s);
    quote!(#runtime::Key::new_unchecked(#hash, #s))
}

fn gen_fields(
    fields: &Fields,
    skip: bool,
    runtime: &Path,
    visitor: &Ident,
    mut names: Option<&mut LocalNames>,
) -> syn::Result<(TokenStream, TokenStream)> {
    let mut bindings = TokenStream::new();
    let mut visits = TokenStream::new();
    for (i, field) in fields.iter().enumerate() {
        // Validate placement even inside an enclosing skip.
        let attrs = extract_attrs(&field.attrs, Placement::Field)?;
        if skip {
            continue;
        }
        let member = match &field.ident {
            Some(name) => Member::Named(name.clone()),
            None => Member::Unnamed(Index::from(i)),
        };
        if attrs.skip {
            if names.is_some() && field.ident.is_none() {
                bindings.extend(quote!(_,));
            }
            continue;
        }

        let label = match &field.ident {
            Some(name) => name.to_string(),
            None => i.to_string(),
        };
        let value = if let Some(names) = &mut names {
            let alias = names.field(i);
            if field.ident.is_some() {
                bindings.extend(quote!(#member: #alias,));
            } else {
                bindings.extend(quote!(#alias,));
            }
            quote!(#alias)
        } else {
            quote!(&self.#member)
        };

        let key = allocative_key(runtime, &label);
        let ty = &field.ty;
        if let Some(visit) = attrs.visit {
            visits.extend(quote! {
                {
                    let mut #visitor = #visitor.enter(#key, ::core::mem::size_of_val::<#ty>(#value));
                    #visit(#value, &mut #visitor);
                    #visitor.exit();
                }
            });
        } else {
            // Specify the type explicitly to prevent implicit conversion.
            visits.extend(quote!(#visitor.visit_field::<#ty>(#key, #value);));
        }
    }
    let pattern = if names.is_none() {
        TokenStream::new()
    } else {
        match fields {
            Fields::Named(_) => quote!({ #bindings .. }),
            Fields::Unnamed(_) if skip => quote!((..)),
            Fields::Unnamed(_) => quote!((#bindings)),
            Fields::Unit => TokenStream::new(),
        }
    };
    Ok((pattern, visits))
}

#[derive(Default)]
struct AllocativeAttrs {
    skip: bool,
    bound: Option<LitStr>,
    visit: Option<Path>,
}

#[derive(Clone, Copy)]
enum Placement {
    Type,
    Variant,
    Field,
}

fn extract_attrs(attrs: &[Attribute], placement: Placement) -> syn::Result<AllocativeAttrs> {
    syn::custom_keyword!(skip);
    syn::custom_keyword!(bound);
    syn::custom_keyword!(visit);

    let mut opts = AllocativeAttrs::default();

    for attr in attrs
        .iter()
        .filter(|attr| attr.path().is_ident("allocative"))
    {
        attr.parse_args_with(|input: ParseStream| {
            loop {
                if let Ok(option) = input.parse::<skip>() {
                    if opts.skip {
                        return Err(syn::Error::new(option.span, "`skip` was set twice"));
                    }
                    opts.skip = true;
                } else if let Ok(option) = input.parse::<bound>() {
                    if !matches!(placement, Placement::Type) {
                        return Err(syn::Error::new(
                            option.span,
                            "`bound` is only supported on types",
                        ));
                    }
                    input.parse::<Token![=]>()?;
                    if opts.bound.is_some() {
                        return Err(syn::Error::new(option.span, "`bound` was set twice"));
                    }
                    opts.bound = Some(input.parse()?);
                } else if let Ok(option) = input.parse::<visit>() {
                    if !matches!(placement, Placement::Field) {
                        return Err(syn::Error::new(
                            option.span,
                            "`visit` is only supported on fields",
                        ));
                    }
                    input.parse::<Token![=]>()?;
                    if opts.visit.is_some() {
                        return Err(syn::Error::new(option.span, "`visit` was set twice"));
                    }
                    opts.visit = Some(input.parse()?);
                }

                if input.is_empty() {
                    return Ok(());
                }
                input.parse::<Token![,]>()?;
            }
        })?;
    }

    Ok(opts)
}
