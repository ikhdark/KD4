use proc_macro2::{TokenStream, TokenTree};
use syn::visit_mut::{self, VisitMut};
use syn::{Block, ExprAwait, ExprPath, FnArg, Item, Macro, Receiver, Signature, TypePath};

pub fn has_self_in_sig(sig: &mut Signature) -> bool {
    let mut visitor = HasSelf(false);
    visitor.visit_signature_mut(sig);
    visitor.0
}

pub fn has_self_in_inputs(sig: &mut Signature) -> bool {
    let mut visitor = HasSelf(false);
    sig.inputs.iter_mut().any(|arg| {
        if let FnArg::Typed(arg) = arg {
            visitor.visit_type_mut(&mut arg.ty);
        }
        visitor.0
    })
}

pub fn can_suspend(block: &mut Block) -> bool {
    struct CanSuspend(bool);

    impl VisitMut for CanSuspend {
        fn visit_expr_await_mut(&mut self, _: &mut ExprAwait) {
            self.0 = true;
        }

        fn visit_macro_mut(&mut self, _: &mut Macro) {
            // Opaque macros may expand to an await expression.
            self.0 = true;
        }

        fn visit_item_mut(&mut self, item: &mut Item) {
            if let Item::Macro(item) = item {
                self.visit_macro_mut(&mut item.mac);
            }
        }
    }

    let mut visitor = CanSuspend(false);
    visitor.visit_block_mut(block);
    visitor.0
}

pub fn has_self_in_block(block: &mut Block) -> bool {
    let mut visitor = HasSelf(false);
    visitor.visit_block_mut(block);
    visitor.0
}

fn has_self_in_token_stream(tokens: TokenStream) -> bool {
    tokens.into_iter().any(|tt| match tt {
        TokenTree::Ident(ident) => ident == "Self",
        TokenTree::Group(group) => has_self_in_token_stream(group.stream()),
        _ => false,
    })
}

fn contains_fn(tokens: TokenStream) -> bool {
    tokens.into_iter().any(|tt| match tt {
        TokenTree::Ident(ident) => ident == "fn",
        TokenTree::Group(group) => contains_fn(group.stream()),
        _ => false,
    })
}

struct HasSelf(bool);

impl VisitMut for HasSelf {
    fn visit_expr_path_mut(&mut self, expr: &mut ExprPath) {
        self.0 |= expr.path.segments[0].ident == "Self";
        visit_mut::visit_expr_path_mut(self, expr);
    }

    fn visit_type_path_mut(&mut self, ty: &mut TypePath) {
        self.0 |= ty.path.segments[0].ident == "Self";
        visit_mut::visit_type_path_mut(self, ty);
    }

    fn visit_receiver_mut(&mut self, _arg: &mut Receiver) {
        self.0 = true;
    }

    fn visit_item_mut(&mut self, _: &mut Item) {
        // Do not recurse into nested items.
    }

    fn visit_macro_mut(&mut self, mac: &mut Macro) {
        if !contains_fn(mac.tokens.clone()) {
            self.0 |= has_self_in_token_stream(mac.tokens.clone());
        }
    }
}
