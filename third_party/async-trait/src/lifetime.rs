use proc_macro2::{Span, TokenStream};
use std::collections::BTreeSet;
use std::mem;
use syn::visit_mut::{self, VisitMut};
use syn::{
    parse_quote_spanned, token, BoundLifetimes, Expr, GenericArgument, GenericParam, Generics,
    Ident, Lifetime, ParenthesizedGenericArguments, ReceiverKind, ReturnType, Signature, Token,
    TraitBound, Type, TypeFnPtr, TypeImplTrait, TypeParamBound, TypeParen, TypePtr, TypeReference,
};

pub struct CollectLifetimes {
    pub elided: Vec<Lifetime>,
    pub explicit: Vec<Lifetime>,
    reserved: BTreeSet<Ident>,
    next: usize,
    in_callback: bool,
    bound: Vec<Lifetime>,
}

impl CollectLifetimes {
    pub fn new(outer: &Generics, sig: &mut Signature) -> Self {
        struct Reserved(BTreeSet<Ident>);

        impl VisitMut for Reserved {
            fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
                self.0.insert(lifetime.ident.clone());
            }

            fn visit_expr_mut(&mut self, _: &mut Expr) {}
        }

        let mut reserved = Reserved(
            outer
                .lifetimes()
                .map(|param| param.lifetime.ident.clone())
                .collect(),
        );
        reserved.visit_signature_mut(sig);
        CollectLifetimes {
            elided: Vec::new(),
            explicit: Vec::new(),
            reserved: reserved.0,
            next: 0,
            in_callback: false,
            bound: Vec::new(),
        }
    }

    pub fn future_lifetime(&mut self, span: Span) -> Lifetime {
        let preferred = Lifetime::new("'async_trait", span);
        if self.reserved.insert(preferred.ident.clone()) {
            preferred
        } else {
            self.fresh("async_trait", span)
        }
    }

    fn fresh(&mut self, prefix: &str, span: Span) -> Lifetime {
        loop {
            let life = Lifetime::new(&format!("'{prefix}{}", self.next), span);
            self.next += 1;
            if self.reserved.insert(life.ident.clone()) {
                return life;
            }
        }
    }

    fn visit_opt_lifetime(&mut self, reference: &Token![&], lifetime: &mut Option<Lifetime>) {
        match lifetime {
            None if !self.in_callback => *lifetime = Some(self.next_lifetime(reference.span)),
            None => {}
            Some(lifetime) => self.visit_lifetime(lifetime),
        }
    }

    fn visit_lifetime(&mut self, lifetime: &mut Lifetime) {
        if lifetime.ident == "_" {
            if !self.in_callback {
                *lifetime = self.next_lifetime(lifetime.span());
            }
        } else if !self.bound.contains(lifetime) {
            self.explicit.push(lifetime.clone());
        }
    }

    fn next_lifetime(&mut self, span: Span) -> Lifetime {
        let life = self.fresh("life", span);
        self.elided.push(life.clone());
        life
    }

    fn enter_binder(&mut self, binder: &Option<BoundLifetimes>) -> usize {
        let start = self.bound.len();
        if let Some(binder) = binder {
            self.bound
                .extend(binder.lifetimes.iter().filter_map(|param| match param {
                    GenericParam::Lifetime(param) => Some(param.lifetime.clone()),
                    _ => None,
                }));
        }
        start
    }
}

impl VisitMut for CollectLifetimes {
    fn visit_receiver_kind_mut(&mut self, receiver: &mut ReceiverKind) {
        match receiver {
            ReceiverKind::Value => {}
            ReceiverKind::Reference(reference, lifetime, _mutability) => {
                self.visit_opt_lifetime(reference, lifetime);
            }
            ReceiverKind::Typed(_colon, ty) => {
                self.visit_type_mut(ty);
            }
            _ => {}
        }
    }

    fn visit_type_reference_mut(&mut self, ty: &mut TypeReference) {
        self.visit_opt_lifetime(&ty.and_token, &mut ty.lifetime);
        visit_mut::visit_type_reference_mut(self, ty);
    }

    fn visit_generic_argument_mut(&mut self, gen: &mut GenericArgument) {
        if let GenericArgument::Lifetime(lifetime) = gen {
            self.visit_lifetime(lifetime);
        }
        visit_mut::visit_generic_argument_mut(self, gen);
    }

    fn visit_type_param_bound_mut(&mut self, bound: &mut TypeParamBound) {
        if let TypeParamBound::Lifetime(lifetime) = bound {
            self.visit_lifetime(lifetime);
        }
        visit_mut::visit_type_param_bound_mut(self, bound);
    }

    fn visit_type_fn_ptr_mut(&mut self, ty: &mut TypeFnPtr) {
        let start = self.enter_binder(&ty.lifetimes);
        let previous = mem::replace(&mut self.in_callback, true);
        visit_mut::visit_type_fn_ptr_mut(self, ty);
        self.in_callback = previous;
        self.bound.truncate(start);
    }

    fn visit_parenthesized_generic_arguments_mut(
        &mut self,
        args: &mut ParenthesizedGenericArguments,
    ) {
        let previous = mem::replace(&mut self.in_callback, true);
        visit_mut::visit_parenthesized_generic_arguments_mut(self, args);
        self.in_callback = previous;
    }

    fn visit_trait_bound_mut(&mut self, bound: &mut TraitBound) {
        let start = self.enter_binder(&bound.lifetimes);
        visit_mut::visit_trait_bound_mut(self, bound);
        self.bound.truncate(start);
    }

    fn visit_bound_lifetimes_mut(&mut self, _: &mut BoundLifetimes) {
        // Declarations in a nested binder are not method input lifetimes.
    }

    fn visit_expr_mut(&mut self, _: &mut Expr) {
        // Array lengths and other const arguments may contain separate items.
    }
}

pub struct AddLifetimeToImplTrait<'a>(pub &'a Lifetime);

impl VisitMut for AddLifetimeToImplTrait<'_> {
    fn visit_type_impl_trait_mut(&mut self, ty: &mut TypeImplTrait) {
        let span = ty.impl_token.span;
        let lifetime = self.0;
        let lifetime = parse_quote_spanned!(span=> #lifetime);
        ty.bounds.insert(0, lifetime);
        if let Some(punct) = ty.bounds.pairs_mut().next().unwrap().punct_mut() {
            punct.span = span;
        }
        visit_mut::visit_type_impl_trait_mut(self, ty);
    }

    fn visit_type_reference_mut(&mut self, ty: &mut TypeReference) {
        parenthesize_impl_trait(&mut ty.elem, ty.and_token.span);
        visit_mut::visit_type_reference_mut(self, ty);
    }

    fn visit_type_ptr_mut(&mut self, ty: &mut TypePtr) {
        parenthesize_impl_trait(&mut ty.elem, ty.star_token.span);
        visit_mut::visit_type_ptr_mut(self, ty);
    }

    fn visit_type_fn_ptr_mut(&mut self, ty: &mut TypeFnPtr) {
        if let ReturnType::Type(arrow, return_type) = &mut ty.output {
            parenthesize_impl_trait(return_type, arrow.spans[0]);
        }
        visit_mut::visit_type_fn_ptr_mut(self, ty);
    }

    fn visit_expr_mut(&mut self, _e: &mut Expr) {
        // Do not recurse into impl Traits inside of an array length expression.
        //
        //    fn outer(arg: [u8; { fn inner(_: impl Trait) {}; 0 }]);
    }
}

fn parenthesize_impl_trait(elem: &mut Type, paren_span: Span) {
    if let Type::ImplTrait(_) = *elem {
        let placeholder = Type::Verbatim(TokenStream::new());
        *elem = Type::Paren(TypeParen {
            attrs: Vec::new(),
            paren_token: token::Paren(paren_span),
            elem: Box::new(mem::replace(elem, placeholder)),
        });
    }
}
