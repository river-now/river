use postgres_types::{FromSql, Type};

/// Owned bytes from a binary PostgreSQL bytea column.
pub(crate) struct Bytea(pub(crate) Vec<u8>);

impl FromSql<'_> for Bytea {
	fn accepts(ty: &Type) -> bool {
		*ty == Type::BYTEA
	}
	fn from_sql(_: &Type, bytes: &[u8]) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
		Ok(Self(bytes.to_vec()))
	}
}
