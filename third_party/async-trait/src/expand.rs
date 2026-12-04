use crate::bound::{has_bound, InferredBound, Supertraits};
use crate::lifetime::{AddLifetimeToImplTrait, CollectLifetimes};
use crate::parse::Item;
use crate::receiver::{can_suspend, has_self_in_block, has_self_in_inputs, has_self_in_sig};
use crate::verbatim::VerbatimFn;
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned, ToTokens};
use std::collections::BTreeSet as Set;
use std::mem;
use syn::punctuated::Punctuated;
use syn::visit_mut::{self, VisitMut};
use syn::{
    parse_quote, parse_quote_spanned, Attribute, Block, FnArg, GenericArgument, GenericParam,
    Generics, Ident, ImplItem, Lifetime, LifetimeParam, Pat, PathArguments, ReceiverKind,
    ReturnType, Signature, Token, TraitItem, Type, TypeInfer, TypePath, WhereClause,
};

impl ToTokens for Item {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        match self {
            Item::Trait(item) => item.to_tokens(tokens),
            Item::Impl(item) => item.to_tokens(tokens),
        }
    }
}

#[derive(Clone, Copy)]
enum Context<'a> {
    Trait {
        generics: &'a Generics,
        supertraits: &'a Supertraits,
    },
    Impl {
        impl_generics: &'a Generics,
        associated_type_impl_traits: &'a Set<Ident>,
    },
}

impl Context<'_> {
    fn generics(&self) -> &Generics {
        match self {
            Context::Trait { generics, .. } => generics,
            Context::Impl { impl_generics, .. } => impl_generics,
        }
    }

    fn with_generics<'a>(self, generics: &'a Generics) -> Context<'a>
    where
        Self: 'a,
    {
        match self {
            Context::Trait { supertraits, .. } => Context::Trait {
                generics,
                supertraits,
            },
            Context::Impl {
                associated_type_impl_traits,
                ..
            } => Context::Impl {
                impl_generics: generics,
                associated_type_impl_traits,
            },
        }
    }

    fn lifetimes<'a>(&'a self, used: &'a [Lifetime]) -> impl Iterator<Item = &'a LifetimeParam> {
        self.generics().params.iter().filter_map(move |param| {
            if let GenericParam::Lifetime(param) = param {
                if used.contains(&param.lifetime) {
                    return Some(param);
                }
            }
            None
        })
    }
}

pub fn expand(input: &mut Item, is_local: bool, alloc: &Ident) -> bool {
    let mut transformed = false;
    match input {
        Item::Trait(input) => {
            let context = Context::Trait {
                generics: &input.generics,
                supertraits: &input.supertraits,
            };
            for inner in mem::take(&mut input.items) {
                match inner {
                    TraitItem::Fn(method) if method.sig.asyncness.is_some() => {
                        transformed = true;
                        let variants = configure_method(
                            context,
                            method,
                            |method| (&mut method.sig, &mut method.attrs),
                            |context, method| {
                                let sig = &mut method.sig;
                                let mut has_self = has_self_in_sig(sig);
                                let mut static_send = false;
                                let has_default = method.default.is_some();
                                if let Some(block) = &mut method.default {
                                    has_self = has_self || has_self_in_block(block);
                                    if has_self && !is_local && sig.receiver().is_none() {
                                        static_send = has_self_in_inputs(sig) || can_suspend(block);
                                    }
                                    transform_block(context, sig, block, alloc);
                                    method.attrs.push(lint_suppress_with_body());
                                } else {
                                    normalize_declaration_patterns(sig);
                                    method.attrs.push(lint_suppress_without_body());
                                }
                                transform_sig(
                                    context,
                                    sig,
                                    has_self,
                                    has_default,
                                    is_local,
                                    static_send,
                                    alloc,
                                );
                            },
                        );
                        input.items.extend(variants.into_iter().map(TraitItem::Fn));
                    }
                    _ => input.items.push(inner),
                }
            }
        }
        Item::Impl(input) => {
            let mut associated_type_impl_traits = Set::new();
            for inner in &input.items {
                if let ImplItem::Type(assoc) = inner {
                    if let Type::ImplTrait(_) = assoc.ty {
                        associated_type_impl_traits.insert(assoc.ident.clone());
                    }
                }
            }

            let context = Context::Impl {
                impl_generics: &input.generics,
                associated_type_impl_traits: &associated_type_impl_traits,
            };
            for inner in mem::take(&mut input.items) {
                match inner {
                    ImplItem::Fn(method) if method.sig.asyncness.is_some() => {
                        transformed = true;
                        let variants = configure_method(
                            context,
                            method,
                            |method| (&mut method.sig, &mut method.attrs),
                            |context, method| {
                                let sig = &mut method.sig;
                                let has_self = has_self_in_sig(sig);
                                transform_block(context, sig, &mut method.block, alloc);
                                transform_sig(context, sig, has_self, false, is_local, false, alloc);
                                method.attrs.push(lint_suppress_with_body());
                            },
                        );
                        input.items.extend(variants.into_iter().map(ImplItem::Fn));
                    }
                    ImplItem::Verbatim(tokens) => {
                        let method = match syn::parse2::<VerbatimFn>(tokens.clone()) {
                            Ok(method) if method.sig.asyncness.is_some() => method,
                            _ => {
                                input.items.push(ImplItem::Verbatim(tokens));
                                continue;
                            }
                        };
                        transformed = true;
                        let variants = configure_method(
                            context,
                            method,
                            |method| (&mut method.sig, &mut method.attrs),
                            |context, method| {
                                let sig = &mut method.sig;
                                let has_self = has_self_in_sig(sig);
                                normalize_declaration_patterns(sig);
                                transform_sig(context, sig, has_self, false, is_local, false, alloc);
                                method.attrs.push(lint_suppress_with_body());
                            },
                        );
                        input.items.extend(
                            variants
                                .into_iter()
                                .map(|method| ImplItem::Verbatim(quote!(#method))),
                        );
                    }
                    _ => input.items.push(inner),
                }
            }
        }
    }
    transformed
}

// A where predicate itself cannot be cfg-attributed. When the receiver or
// an enclosing generic changes, emit methods with disjoint guards so rustc
// sees only the predicates for the configuration that actually exists.
fn configure_method<T: Clone>(
    context: Context,
    mut method: T,
    parts: fn(&mut T) -> (&mut Signature, &mut Vec<Attribute>),
    mut apply: impl FnMut(Context, &mut T),
) -> Vec<T> {
    enum Dependent {
        Argument(usize),
        Outer(Ident),
    }

    let (sig, _) = parts(&mut method);
    let mut dependent = Vec::new();
    if !sig.inputs.iter().any(|arg| match arg {
        FnArg::Receiver(arg) => !arg.attrs.is_empty(),
        FnArg::Typed(arg) => !arg.attrs.is_empty(),
    }) && !context.generics().params.iter().any(|param| match param {
        GenericParam::Lifetime(param) => !param.attrs.is_empty(),
        GenericParam::Type(param) => !param.attrs.is_empty(),
        _ => false,
    }) {
        apply(context, &mut method);
        return vec![method];
    }

    // Only branch on an argument configuration when the argument would
    // contribute to the rewritten signature. Other captures carry their
    // parameter's attributes directly and don't require duplicating methods.
    let mut used = CollectLifetimes::new(context.generics(), sig);
    let mut used_types = Set::new();
    for (index, arg) in sig.inputs.iter_mut().enumerate() {
        match arg {
            FnArg::Receiver(receiver) => {
                if let Some(condition) = cfg_condition(&receiver.attrs) {
                    dependent.push((condition, Dependent::Argument(index)));
                }
                used.visit_receiver_mut(&mut receiver.clone());
            }
            FnArg::Typed(arg) => {
                let (elided, explicit) = (used.elided.len(), used.explicit.len());
                used.visit_type_mut(&mut arg.ty.clone());

                let mut captured = EnclosingTypes::new(context.generics());
                captured.visit_type_mut(&mut arg.ty);
                let signature_dependency = used.elided.len() != elided
                    || used.explicit.len() != explicit
                    || !captured.used.is_empty();
                used_types.extend(captured.used);
                if signature_dependency {
                    if let Some(condition) = cfg_condition(&arg.attrs) {
                        dependent.push((condition, Dependent::Argument(index)));
                    }
                }
            }
        }
    }
    for param in &context.generics().params {
        let (name, attrs) = match param {
            GenericParam::Lifetime(param) if used.explicit.contains(&param.lifetime) => {
                (&param.lifetime.ident, &param.attrs)
            }
            GenericParam::Type(param) if used_types.contains(&param.ident) => {
                (&param.ident, &param.attrs)
            }
            _ => continue,
        };
        if let Some(condition) = cfg_condition(attrs) {
            dependent.push((condition, Dependent::Outer(name.clone())));
        }
    }
    if dependent.is_empty() {
        apply(context, &mut method);
        return vec![method];
    }

    // The receiver and several generics commonly use the same condition. Split
    // once per syntax-identical condition rather than per affected declaration.
    let mut groups = Vec::<(String, TokenStream, Vec<Dependent>)>::new();
    for (condition, dependent) in dependent {
        let key = condition.to_string();
        match groups.iter_mut().find(|group| group.0 == key) {
            Some(group) => group.2.push(dependent),
            None => groups.push((key, condition, vec![dependent])),
        }
    }
    let mut variants = vec![(Vec::new(), Set::new(), Set::new())];
    for (_, condition, dependent) in groups {
        let mut disabled = variants.clone();
        for (conditions, _, _) in &mut variants {
            conditions.push(condition.clone());
        }
        for (conditions, arguments, outer) in &mut disabled {
            conditions.push(quote!(not(#condition)));
            for entry in &dependent {
                match entry {
                    Dependent::Argument(index) => {
                        arguments.insert(*index);
                    }
                    Dependent::Outer(name) => {
                        outer.insert(name.clone());
                    }
                }
            }
        }
        variants.extend(disabled);
    }

    variants
        .into_iter()
        .map(|(conditions, absent_args, absent_outer)| {
            let mut method = method.clone();
            let (sig, attrs) = parts(&mut method);
            attrs.push(parse_quote!(#[cfg(all(#(#conditions),*))]));
            if !absent_args.is_empty() {
                sig.inputs = mem::take(&mut sig.inputs)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, arg)| (!absent_args.contains(&index)).then_some(arg))
                    .collect();
            }
            let mut generics = context.generics().clone();
            generics.params = mem::take(&mut generics.params)
                .into_iter()
                .filter(|param| match param {
                    GenericParam::Lifetime(param) => !absent_outer.contains(&param.lifetime.ident),
                    GenericParam::Type(param) => !absent_outer.contains(&param.ident),
                    _ => true,
                })
                .collect();
            apply(context.with_generics(&generics), &mut method);
            method
        })
        .collect()
}

fn cfg_condition(attrs: &[Attribute]) -> Option<TokenStream> {
    fn condition(meta: &syn::Meta) -> Option<TokenStream> {
        use syn::parse::Parser;

        let list = match meta {
            syn::Meta::List(list) => list,
            _ => return None,
        };
        if list.path.is_ident("cfg") {
            Some(list.tokens.clone())
        } else if list.path.is_ident("cfg_attr") {
            let args = Punctuated::<syn::Meta, Token![,]>::parse_terminated
                .parse2(list.tokens.clone())
                .ok()?;
            let mut args = args.iter();
            let guard = args.next()?;
            let enabled: Vec<_> = args.filter_map(condition).collect();
            if enabled.is_empty() {
                None
            } else {
                Some(quote!(any(not(#guard), all(#(#enabled),*))))
            }
        } else {
            None
        }
    }

    let mut conditions = attrs.iter().filter_map(|attr| condition(&attr.meta));
    let first = conditions.next()?;
    let rest: Vec<_> = conditions.collect();
    if rest.is_empty() {
        Some(first)
    } else {
        Some(quote!(all(#first, #(#rest),*)))
    }
}

fn normalize_declaration_patterns(sig: &mut Signature) {
    // Declarations cannot have mutable binding patterns. Receiver type
    // mutability lives in ReceiverKind and must not be stripped.
    for arg in &mut sig.inputs {
        match arg {
            FnArg::Receiver(receiver) => receiver.mutability = None,
            FnArg::Typed(arg) => {
                if simple_binding(&arg.pat).is_some() {
                    if let Pat::Ident(pat) = &mut *arg.pat {
                        pat.mutability = None;
                    }
                }
            }
        }
    }
}

fn lint_suppress_with_body() -> Attribute {
    parse_quote! {
        #[allow(
            elided_named_lifetimes,
            clippy::async_yields_async,
            clippy::diverging_sub_expression,
            clippy::let_unit_value,
            clippy::needless_arbitrary_self_type,
            clippy::no_effect_underscore_binding,
            clippy::shadow_same,
            clippy::type_complexity,
            clippy::type_repetition_in_bounds,
            clippy::used_underscore_binding
        )]
    }
}

fn lint_suppress_without_body() -> Attribute {
    parse_quote! {
        #[allow(
            elided_named_lifetimes,
            clippy::type_complexity,
            clippy::type_repetition_in_bounds
        )]
    }
}

// Input:
//     async fn f<T>(&self, x: &T) -> Ret;
//
// Output:
//     fn f<'life0, 'life1, 'async_trait, T>(
//         &'life0 self,
//         x: &'life1 T,
//     ) -> Pin<Box<dyn Future<Output = Ret> + Send + 'async_trait>>
//     where
//         'life0: 'async_trait,
//         'life1: 'async_trait,
//         T: 'async_trait,
//         Self: Sync + 'async_trait;
fn transform_sig(
    context: Context,
    sig: &mut Signature,
    has_self: bool,
    has_default: bool,
    is_local: bool,
    static_send: bool,
    alloc: &Ident,
) {
    sig.fn_token.span = sig.asyncness.take().unwrap().span;

    let (ret_arrow, ret) = match &sig.output {
        ReturnType::Default => (quote!(->), quote!(())),
        ReturnType::Type(arrow, ret) => (quote!(#arrow), quote!(#ret)),
    };

    let mut lifetimes = CollectLifetimes::new(context.generics(), sig);
    let future = lifetimes.future_lifetime(sig.ident.span());
    for arg in &mut sig.inputs {
        match arg {
            FnArg::Receiver(arg) => lifetimes.visit_receiver_mut(arg),
            FnArg::Typed(arg) => lifetimes.visit_type_mut(&mut arg.ty),
        }
    }

    for param in &mut sig.generics.params {
        match param {
            GenericParam::Type(param) => {
                let param_name = &param.ident;
                let span = match param.colon_token.take() {
                    Some(colon_token) => colon_token.span,
                    None => param_name.span(),
                };
                if param.attrs.is_empty() {
                    let bounds = mem::take(&mut param.bounds);
                    where_clause_or_default(&mut sig.generics.where_clause)
                        .predicates
                        .push(parse_quote_spanned!(span=> #param_name: #future + #bounds));
                } else {
                    param.colon_token = Some(Token![:](span));
                    param.bounds.push(parse_quote!(#future));
                }
            }
            GenericParam::Lifetime(param) => {
                let param_name = &param.lifetime;
                let span = match param.colon_token.take() {
                    Some(colon_token) => colon_token.span,
                    None => param_name.span(),
                };
                if param.attrs.is_empty() {
                    let bounds = mem::take(&mut param.bounds);
                    where_clause_or_default(&mut sig.generics.where_clause)
                        .predicates
                        .push(parse_quote_spanned!(span=> #param: #future + #bounds));
                } else {
                    param.bounds.push(parse_quote!(#future));
                }
            }
            GenericParam::Const(_) => {}
        }
    }

    for param in context.lifetimes(&lifetimes.explicit) {
        let param = &param.lifetime;
        let span = param.span();
        where_clause_or_default(&mut sig.generics.where_clause)
            .predicates
            .push(parse_quote_spanned!(span=> #param: #future));
    }

    for arg in &mut sig.inputs {
        if let FnArg::Typed(arg) = arg {
            add_enclosing_type_bounds(
                context.generics(),
                &mut arg.ty,
                &future,
                &mut sig.generics.where_clause,
            );
        }
    }

    if sig.generics.lt_token.is_none() {
        sig.generics.lt_token = Some(Token![<](sig.ident.span()));
    }
    if sig.generics.gt_token.is_none() {
        sig.generics.gt_token = Some(Token![>](sig.paren_token.span.join()));
    }

    for elided in lifetimes.elided {
        sig.generics.params.push(parse_quote!(#elided));
        where_clause_or_default(&mut sig.generics.where_clause)
            .predicates
            .push(parse_quote_spanned!(elided.span()=> #elided: #future));
    }

    sig.generics.params.push(parse_quote!(#future));

    if has_self {
        let bounds: &[InferredBound] = if is_local || !has_default {
            &[]
        } else if let Some(receiver) = sig.receiver() {
            match &receiver.kind {
                ReceiverKind::Reference(_, _, None) => &[InferredBound::Sync],
                ReceiverKind::Typed(_, ty) => receiver_bounds(ty, InferredBound::Send),
                _ => &[InferredBound::Send],
            }
        } else if static_send {
            &[InferredBound::Send]
        } else {
            &[]
        };

        let bounds = bounds.iter().filter(|bound| match context {
            Context::Trait { supertraits, .. } => has_default && !has_bound(supertraits, bound),
            Context::Impl { .. } => false,
        });

        where_clause_or_default(&mut sig.generics.where_clause)
            .predicates
            .push(parse_quote! {
                Self: #(#bounds +)* #future
            });
    }

    for (i, arg) in sig.inputs.iter_mut().enumerate() {
        if let FnArg::Typed(arg) = arg {
            if simple_binding(&arg.pat).is_some() {
                if !matches!(*arg.ty, Type::Reference(_)) {
                    if let Pat::Ident(pat) = &mut *arg.pat {
                        pat.mutability = None;
                    }
                }
            } else {
                let positional = positional_arg(i, &arg.pat);
                arg.pat = parse_quote!(#positional);
            }
            AddLifetimeToImplTrait(&future).visit_type_mut(&mut arg.ty);
        }
    }

    let bounds = if is_local {
        quote!(#future)
    } else {
        quote!(::core::marker::Send + #future)
    };
    sig.output = parse_quote! {
        #ret_arrow ::core::pin::Pin<#alloc::boxed::Box<
            dyn ::core::future::Future<Output = #ret> + #bounds
        >>
    };
}

// Keep the original receiver binding available while moving the whole receiver
// into the future. In particular, opaque macro input must see `self` unchanged.
// For other arguments bind patterns inside the future, against named storage
// that also retains any owned fields the pattern doesn't move.
fn transform_block(context: Context, sig: &mut Signature, block: &mut Block, alloc: &Ident) {
    let decls = sig
        .inputs
        .iter()
        .enumerate()
        .map(|(i, arg)| match arg {
            FnArg::Receiver(arg) => {
                let condition = cfg_condition(&arg.attrs).map(|cfg| quote!(#[cfg(#cfg)]));
                let self_token = &arg.self_token;
                quote! {
                    #condition
                    let _ = &#self_token;
                }
            }
            FnArg::Typed(arg) => {
                let condition = cfg_condition(&arg.attrs).map(|cfg| quote!(#[cfg(#cfg)]));
                let pat = &arg.pat;
                if let Some(binding) = simple_binding(pat) {
                    if matches!(*arg.ty, Type::Reference(_)) {
                        // Preserve ordinary reference bindings: an unused
                        // non-Send reference was not captured by the future.
                        return quote!();
                    }
                    let ident = &binding.ident;
                    quote! {
                        #condition
                        let #pat = #ident;
                    }
                } else {
                    let ident = positional_arg(i, pat);
                    if let Pat::Wild(_) = **pat {
                        quote! {
                            #condition
                            let #ident = #ident;
                        }
                    } else {
                        quote! {
                            #condition
                            #[allow(unused_mut)]
                            let mut #ident = #ident;
                            #condition
                            let #pat = #ident;
                        }
                    }
                }
            }
        })
        .collect::<Vec<_>>();

    let let_ret = match &mut sig.output {
        ReturnType::Default => quote! {
            #(#decls)*
            let _: () = #block;
        },
        ReturnType::Type(_, ret) => {
            if contains_associated_type_impl_trait(context, ret) {
                if decls.is_empty() {
                    let stmts = &block.stmts;
                    quote!(#(#stmts)*)
                } else {
                    quote!(#(#decls)* #block)
                }
            } else {
                let mut ret = ret.clone();
                replace_impl_trait_with_infer(&mut ret);
                quote! {
                    // Give explicit `return` expressions and the tail expression
                    // their expected type, without introducing a named pattern.
                    if false {
                        return ::core::option::Option::None::<#ret>.unwrap();
                    }
                    #(#decls)*
                    #[allow(unreachable_code)]
                    return ::core::convert::identity::<#ret>(#block);
                }
            }
        }
    };
    let box_pin = quote_spanned!(sig.asyncness.unwrap().span=>
        #alloc::boxed::Box::pin(async move { #let_ret })
    );
    block.stmts = parse_quote!(#box_pin);
}

fn receiver_bounds(ty: &Type, bound: InferredBound) -> &'static [InferredBound] {
    match ty {
        Type::Paren(ty) => receiver_bounds(&ty.elem, bound),
        Type::Group(ty) => receiver_bounds(&ty.elem, bound),
        Type::Reference(ty) => receiver_bounds(
            &ty.elem,
            if ty.mutability.is_none() {
                InferredBound::Sync
            } else {
                bound
            },
        ),
        Type::Path(ty) if ty.qself.is_none() => {
            let segment = ty.path.segments.last().unwrap();
            if let PathArguments::AngleBracketed(arguments) = &segment.arguments {
                if let Some(GenericArgument::Type(inner)) = arguments.args.first() {
                    if segment.ident == "Pin" || segment.ident == "Box" {
                        return receiver_bounds(inner, bound);
                    }
                    if segment.ident == "Arc" {
                        return &[InferredBound::Sync, InferredBound::Send];
                    }
                }
            }
            single_bound(bound)
        }
        _ => single_bound(bound),
    }
}

fn single_bound(bound: InferredBound) -> &'static [InferredBound] {
    match bound {
        InferredBound::Send => &[InferredBound::Send],
        InferredBound::Sync => &[InferredBound::Sync],
    }
}

fn simple_binding(pat: &Pat) -> Option<&syn::PatIdent> {
    match pat {
        Pat::Ident(pat) if pat.by_ref.is_none() && pat.subpat.is_none() => Some(pat),
        _ => None,
    }
}

fn positional_arg(i: usize, pat: &Pat) -> Ident {
    let span = syn::spanned::Spanned::span(pat).resolved_at(Span::mixed_site());
    format_ident!("__arg{}", i, span = span)
}

fn contains_associated_type_impl_trait(context: Context, ret: &mut Type) -> bool {
    struct AssociatedTypeImplTraits<'a> {
        set: &'a Set<Ident>,
        contains: bool,
    }

    impl<'a> VisitMut for AssociatedTypeImplTraits<'a> {
        fn visit_type_path_mut(&mut self, ty: &mut TypePath) {
            if ty.qself.is_none()
                && ty.path.segments.len() == 2
                && ty.path.segments[0].ident == "Self"
                && self.set.contains(&ty.path.segments[1].ident)
            {
                self.contains = true;
            }
            visit_mut::visit_type_path_mut(self, ty);
        }
    }

    match context {
        Context::Trait { .. } => false,
        Context::Impl {
            associated_type_impl_traits,
            ..
        } => {
            let mut visit = AssociatedTypeImplTraits {
                set: associated_type_impl_traits,
                contains: false,
            };
            visit.visit_type_mut(ret);
            visit.contains
        }
    }
}

fn add_enclosing_type_bounds(
    generics: &Generics,
    ty: &mut Type,
    future: &Lifetime,
    where_clause: &mut Option<WhereClause>,
) {
    let mut capture = EnclosingTypes::new(generics);
    capture.visit_type_mut(ty);
    if capture.used.is_empty() {
        return;
    }
    if capture.can_repeat {
        // Bound the captured argument, not all parameters it mentions: for
        // instance, a projection can outlive the type it is projected from.
        let span = syn::spanned::Spanned::span(ty);
        where_clause_or_default(where_clause)
            .predicates
            .push(parse_quote_spanned!(span=> #ty: #future));
    } else if let Type::Tuple(tuple) = ty {
        // A tuple can contain independent components we cannot spell in a
        // where clause, such as an anonymous argument generic.
        for element in &mut tuple.elems {
            add_enclosing_type_bounds(generics, element, future, where_clause);
        }
    }
}

struct EnclosingTypes<'a> {
    generics: &'a Generics,
    used: Set<Ident>,
    can_repeat: bool,
}

impl<'a> EnclosingTypes<'a> {
    fn new(generics: &'a Generics) -> Self {
        EnclosingTypes {
            generics,
            used: Set::new(),
            can_repeat: true,
        }
    }
}

impl VisitMut for EnclosingTypes<'_> {
    fn visit_type_path_mut(&mut self, ty: &mut TypePath) {
        if ty.qself.is_none() && ty.path.leading_colon.is_none() {
            let head = &ty.path.segments[0].ident;
            if self
                .generics
                .type_params()
                .any(|param| param.ident == *head)
            {
                self.used.insert(head.clone());
            }
            if head == "Self" {
                self.can_repeat = false;
            }
        }
        visit_mut::visit_type_path_mut(self, ty);
    }

    fn visit_type_impl_trait_mut(&mut self, _: &mut syn::TypeImplTrait) {
        // The future captures the anonymous type, not its trait arguments.
        self.can_repeat = false;
    }

    fn visit_type_fn_ptr_mut(&mut self, _: &mut syn::TypeFnPtr) {
        // Function pointers do not capture values of their input/output types.
    }

    fn visit_expr_mut(&mut self, _: &mut syn::Expr) {}

    fn visit_macro_mut(&mut self, _: &mut syn::Macro) {
        // Invoking a user type macro twice need not produce the same type.
        self.can_repeat = false;
    }
}

fn where_clause_or_default(clause: &mut Option<WhereClause>) -> &mut WhereClause {
    clause.get_or_insert_with(|| WhereClause {
        where_token: Default::default(),
        predicates: Punctuated::new(),
    })
}

fn replace_impl_trait_with_infer(ty: &mut Type) {
    struct ReplaceImplTraitWithInfer;

    impl VisitMut for ReplaceImplTraitWithInfer {
        fn visit_expr_mut(&mut self, _: &mut syn::Expr) {
            // Expressions can contain independent item signatures.
        }

        fn visit_type_mut(&mut self, ty: &mut Type) {
            if let Type::ImplTrait(impl_trait) = ty {
                *ty = Type::Infer(TypeInfer {
                    attrs: Vec::new(),
                    underscore_token: Token![_](impl_trait.impl_token.span),
                });
            }
            visit_mut::visit_type_mut(self, ty);
        }
    }

    ReplaceImplTraitWithInfer.visit_type_mut(ty);
}
