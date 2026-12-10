extern crate proc_macro;

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Fields, Index, parse_macro_input};

#[proc_macro_derive(
    ChiaSerial,
    attributes(chia_skip_sexp, chia_optional_with_previous, chia_generator_fields)
)]
pub fn derive_chia_serial(input: TokenStream) -> TokenStream {
    let input: DeriveInput = parse_macro_input!(input);
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let name = input.ident;
    let (to_bytes, from_bytes) = create_to_bytes(&input.data, &format_ident!("append_bytes"));
    let (digest_bytes, _) = create_to_bytes(&input.data, &format_ident!("append_digest_bytes"));
    let core = resolve_crate_path("dg_xch_core");
    let from_sexp = create_sexp_from(&input.data, &core);
    let generated = quote! {
        impl #impl_generics dg_xch_serialize::ChiaSerialize for #name #ty_generics #where_clause {
            fn to_bytes(&self, macro_chia_protocol_version: dg_xch_serialize::ChiaProtocolVersion) -> Result<Vec<u8>, std::io::Error> {
                let mut bytes = Vec::new();
                dg_xch_serialize::ChiaSerialize::append_bytes(self, &mut bytes, macro_chia_protocol_version)?;
                Ok(bytes)
            }
            fn append_bytes(&self, bytes: &mut Vec<u8>, macro_chia_protocol_version: dg_xch_serialize::ChiaProtocolVersion) -> Result<(), std::io::Error> {
                #to_bytes
            }
            fn append_digest_bytes(&self, bytes: &mut Vec<u8>, macro_chia_protocol_version: dg_xch_serialize::ChiaProtocolVersion) -> Result<(), std::io::Error> {
                #digest_bytes
            }
            fn from_bytes(bytes: &mut std::io::Cursor<&[u8]>, macro_chia_protocol_version: dg_xch_serialize::ChiaProtocolVersion) -> Result<Self, std::io::Error>
            where
                Self: Sized,
            {
                #from_bytes
            }
        }
        impl From<&#name> for #core::clvm::sexp::SExp<'static> {
            fn from(val: &#name) -> #core::clvm::sexp::SExp<'static> {
                #from_sexp
            }
        }
        impl From<#name> for #core::clvm::sexp::SExp<'static> {
            fn from(val: #name) -> #core::clvm::sexp::SExp<'static> {
                (&val).into()
            }
        }
    };
    generated.into()
}

fn create_to_bytes(data: &Data, append: &syn::Ident) -> (TokenStream2, TokenStream2) {
    match data {
        Data::Struct(s) => {
            match s.fields {
                Fields::Named(ref fields) => {
                    let mut to_bytes = Vec::new();
                    let mut names = Vec::new();
                    let mut members = fields.named.iter().peekable();
                    while let Some(field) = members.next() {
                        let name = &field.ident;
                        if field
                            .attrs
                            .iter()
                            .any(|attr| attr.path().is_ident("chia_generator_fields"))
                        {
                            let core = resolve_crate_path("dg_xch_core");
                            let mut following = members.by_ref().take(3).map(|field| &field.ident);
                            let (Some(refs), Some(buffer), Some(block_version)) =
                                (following.next(), following.next(), following.next())
                            else {
                                let error = quote_spanned!(field.span()=>compile_error!("expected generator, references, raw buffer and version fields"););
                                return (error.clone(), error);
                            };
                            to_bytes.push(quote_spanned! {field.span()=>
                                #core::blockchain::block_generator_fields::append(self.#name.as_ref(), &self.#refs, self.#buffer.as_ref(), self.#block_version, bytes, macro_chia_protocol_version)?;
                            });
                            names.push(quote_spanned! {field.span()=>
                                let (#name, #refs, #buffer, #block_version) = #core::blockchain::block_generator_fields::read(bytes, macro_chia_protocol_version)?;
                            });
                        } else if let Some(paired) = members.next_if(|next| {
                            next.attrs
                                .iter()
                                .any(|attr| attr.path().is_ident("chia_optional_with_previous"))
                        }) {
                            let second = &paired.ident;
                            let helper = if append == "append_bytes" {
                                format_ident!("append_option_pair")
                            } else {
                                format_ident!("append_digest_option_pair")
                            };
                            to_bytes.push(quote_spanned! {field.span()=>
                                dg_xch_serialize::#helper(self.#name.as_ref(), self.#second.as_ref(), bytes, macro_chia_protocol_version)?;
                            });
                            names.push(quote_spanned! {field.span()=>
                                let (#name, #second) = dg_xch_serialize::read_option_pair(bytes, macro_chia_protocol_version)?;
                            });
                        } else {
                            to_bytes.push(quote_spanned! {field.span()=>
                                dg_xch_serialize::ChiaSerialize::#append(&self.#name, bytes, macro_chia_protocol_version)?;
                            });
                            names.push(quote_spanned! {field.span()=>
                                let #name = dg_xch_serialize::ChiaSerialize::from_bytes(bytes, macro_chia_protocol_version)?;
                            });
                        }
                    }
                    let assign = fields.named.iter().map(|f| {
                        let name = &f.ident;
                        quote_spanned! {f.span()=>
                            #name,
                        }
                    });
                    (
                        quote! {
                            #(#to_bytes)*
                            Ok(())
                        },
                        quote! {
                            #(#names)*
                            Ok(Self {
                                #(#assign)*
                            })
                        },
                    )
                }
                Fields::Unnamed(ref fields) => {
                    let to_bytes = fields.unnamed.iter().enumerate().map(|(i, f)| {
                        let index = Index::from(i);
                        quote_spanned! {f.span()=>
                            dg_xch_serialize::ChiaSerialize::#append(&self.#index, bytes, macro_chia_protocol_version)?;
                        }
                    });

                    let names = fields.unnamed.iter().enumerate().map(|(i, f)| {
                        let name_ident = format_ident!("s_{}", i);
                        quote_spanned! {f.span()=>
                            let #name_ident = dg_xch_serialize::ChiaSerialize::from_bytes(bytes, macro_chia_protocol_version)?;
                        }
                    });

                    let assign = fields.unnamed.iter().enumerate().map(|(i, f)| {
                        let index = Index::from(i);
                        let name_ident = format_ident!("s_{}", i);
                        quote_spanned! {f.span()=>
                            #index: #name_ident,
                        }
                    });

                    (
                        quote! {
                            #(#to_bytes)*
                            Ok(())
                        },
                        quote! {
                            #(#names)*
                            Ok(Self {
                                #(#assign)*
                            })
                        },
                    )
                }
                Fields::Unit => {
                    // Unit structs cannot own more than 0 bytes of heap memory.
                    todo!()
                }
            }
        }
        Data::Enum(e) => (
            quote_spanned! {e.enum_token.span()=>
                bytes.push(*self as u8);
                Ok(())
            },
            quote_spanned! {e.enum_token.span()=>
                use std::io::Read;
                let mut enum_buf: [u8; 1] = [0; 1];
                bytes.read_exact(&mut enum_buf)?;
                Ok(enum_buf[0].into())
            },
        ),
        Data::Union(_u) => {
            todo!()
        }
    }
}

fn create_sexp_from(data: &Data, core: &TokenStream2) -> TokenStream2 {
    match data {
        Data::Struct(s) => {
            match s.fields {
                Fields::Named(ref fields) => {
                    if fields.named.is_empty() {
                        quote! {
                            #core::constants::NULL_SEXP
                        }
                    } else {
                        let to_sexp = fields
                            .named
                            .iter()
                            .filter(|f| {
                                !f.attrs.iter().any(|a| a.path().is_ident("chia_skip_sexp"))
                            })
                            .map(|f| {
                                let name = &f.ident;
                                quote_spanned! {f.span()=>
                                    #core::clvm::sexp::SExp::from(&val.#name),
                                }
                            });
                        create_sexp_list(to_sexp, core)
                    }
                }
                Fields::Unnamed(ref fields) => {
                    let to_sexp = fields.unnamed.iter().enumerate().map(|(i, f)| {
                        let index = Index::from(i);
                        quote_spanned! {f.span()=>
                            #core::clvm::sexp::SExp::from(&val.#index),
                        }
                    });
                    create_sexp_list(to_sexp, core)
                }
                Fields::Unit => {
                    // Unit structs cannot own more than 0 bytes of heap memory.
                    todo!()
                }
            }
        }
        Data::Enum(e) => quote_spanned! {e.enum_token.span()=>
            #core::clvm::sexp::SExp::from(*val as u8)
        },
        Data::Union(_u) => {
            todo!()
        }
    }
}

fn create_sexp_list(
    fields: impl Iterator<Item = TokenStream2>,
    core: &TokenStream2,
) -> TokenStream2 {
    let fields: Vec<_> = fields.collect();
    let count = fields.len();
    if count == 0 {
        return quote! { #core::constants::NULL_SEXP };
    }
    quote! {
        {
            // Evaluate field conversions in declaration order, then consume the array
            // backwards to avoid the temporary Vec and clones in borrowed-array conversion.
            let macro_chia_sexp_fields: [#core::clvm::sexp::SExp<'_>; #count] = [
                #(#fields)*
            ];
            ::std::iter::IntoIterator::into_iter(macro_chia_sexp_fields)
                .rev()
                .map(|field| field.to_owned())
                .fold(#core::constants::NULL_SEXP, |tail, field| field.cons(tail))
        }
    }
}

fn resolve_crate_path(wanted: &str) -> TokenStream2 {
    match crate_name(wanted) {
        Ok(FoundCrate::Itself) => {
            // Caller is the same crate we’re targeting (e.g. tests inside that crate)
            let ident = format_ident!("crate");
            quote!(#ident)
        }
        Ok(FoundCrate::Name(actual)) => {
            // Caller renamed the crate; use the actual name
            let ident = format_ident!("{}", actual);
            quote!(::#ident)
        }
        Err(_) => {
            // Fallback: assume the published name is usable
            let ident = format_ident!("{}", wanted);
            quote!(::#ident)
        }
    }
}
