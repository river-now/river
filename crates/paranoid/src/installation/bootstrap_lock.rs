use crate::db::{DatabaseError, SqlTemplate, Tx, Write, owned_portable_query, sql_template};

use crate::contract::constants::{
	DB_INSTALLATION_ACQUIRE_TRANSACTION_LOCK_LABEL as ACQUIRE_TRANSACTION_LOCK_LABEL,
	INSTALLATION_BOOTSTRAP_LOCK_CLASS_ID as ADVISORY_LOCK_CLASS_ID,
	INSTALLATION_BOOTSTRAP_LOCK_OBJECT_ID as ADVISORY_LOCK_OBJECT_ID,
	INSTALLATION_BOOTSTRAP_LOCK_SQL,
};

const ACQUIRE_TRANSACTION_LOCK_TEMPLATE: SqlTemplate =
	sql_template!(INSTALLATION_BOOTSTRAP_LOCK_SQL);

pub(crate) async fn acquire_transaction_lock(tx: &mut Tx<'_, Write>) -> Result<(), DatabaseError> {
	tx.exec(
		ACQUIRE_TRANSACTION_LOCK_LABEL,
		owned_portable_query(ACQUIRE_TRANSACTION_LOCK_TEMPLATE)
			.bind_validated(ADVISORY_LOCK_CLASS_ID)
			.bind_validated(ADVISORY_LOCK_OBJECT_ID),
	)
	.await?;
	Ok(())
}
