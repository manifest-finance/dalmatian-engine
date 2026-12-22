//! Transaction and event filtering functionality.
//!
//! Implements the core filtering logic for monitoring blockchain activity:
//! - Block filtering for different chain types
//! - Match handling and processing
//! - Chain-specific helper functions

use alloy::core::json_abi::JsonAbi;

use crate::models::{ContractSpec, EVMMatchParamEntry};

mod error;
#[cfg(fuzzing)]
pub mod expression;
#[cfg(not(fuzzing))]
mod expression;
mod filter_match;
mod filters;

pub use error::FilterError;
pub use filter_match::handle_match;

pub use filters::{
	evm::{
		evaluator::{EVMArgs, EVMConditionEvaluator},
		filter::{EVMBlockFilter, EVM_TRANSACTION_PARAMS},
		helpers as evm_helpers,
	},
	midnight::{filter::MidnightBlockFilter, helpers as midnight_helpers},
	solana::{
		evaluator::{SolanaArgs, SolanaConditionEvaluator},
		filter::SolanaBlockFilter,
		helpers as solana_helpers,
	},
	stellar::{
		evaluator::{StellarArgs, StellarConditionEvaluator},
		filter::{EventMap, StellarBlockFilter},
		helpers as stellar_helpers,
	},
	BlockFilter, FilterService, FilterServiceTrait,
};

pub use expression::{ComparisonOperator, ConditionEvaluator, EvaluationError, LiteralValue};

/// Checks that a filter expression parses, without evaluating it against any arguments.
pub fn validate_expression(expr: &str) -> Result<(), String> {
	expression::parse(expr)
		.map(|_| ())
		.map_err(|e| e.to_string())
}

/// A placeholder value of an EVM parameter kind, or `None` for kinds whose evaluation depends on
/// the value's structure (arrays, tuples) and so cannot be checked without real data.
fn evm_placeholder_value(kind: &str) -> Option<&'static str> {
	let kind = kind.to_lowercase();
	let integer = kind
		.strip_prefix("uint")
		.or_else(|| kind.strip_prefix("int"))
		.is_some_and(|bits| bits.parse::<u16>().is_ok());
	match kind.as_str() {
		_ if integer => Some("0"),
		"address" => Some("0x0000000000000000000000000000000000000000"),
		"string" | "bytes" => Some(""),
		"bytes32" => Some("0x0000000000000000000000000000000000000000000000000000000000000000"),
		"bool" => Some("false"),
		_ => None,
	}
}

/// Checks an EVM filter expression against the parameters it will be evaluated with.
///
/// `params` lists the `(name, kind)` pairs available to the expression; a name may appear with
/// more than one kind when several ABIs define the same signature. Each condition must name one
/// of them. A condition on a scalar parameter with no accessors is also evaluated against a
/// placeholder value of each kind, which rejects an operator or literal the evaluator refuses for
/// every value of that kind (`value >= 'abc'`, `to > 5`). The EVM filter logs such evaluation
/// errors and skips the condition, so without this check the monitor would silently never match.
pub fn validate_evm_expression(expr: &str, params: &[(String, String)]) -> Result<(), String> {
	let parsed = expression::parse(expr).map_err(|e| e.to_string())?;
	expression::try_for_each_condition(&parsed, &mut |name, has_accessors, condition| {
		let kinds: Vec<&str> = params
			.iter()
			.filter(|(n, _)| n == name)
			.map(|(_, k)| k.as_str())
			.collect();
		if kinds.is_empty() {
			let mut available: Vec<&str> = params.iter().map(|(n, _)| n.as_str()).collect();
			available.sort_unstable();
			available.dedup();
			let available = if available.is_empty() {
				"none".to_string()
			} else {
				available.join(", ")
			};
			return Err(format!(
				"unknown parameter '{}' (available: {})",
				name, available
			));
		}
		if has_accessors {
			return Ok(());
		}
		let mut first_error = None;
		for kind in &kinds {
			let Some(value) = evm_placeholder_value(kind) else {
				return Ok(());
			};
			let args = vec![EVMMatchParamEntry {
				name: name.to_string(),
				value: value.to_string(),
				kind: kind.to_string(),
				indexed: false,
			}];
			match expression::evaluate(condition, &EVMConditionEvaluator::new(&args)) {
				Ok(_) => return Ok(()),
				Err(e) => {
					first_error.get_or_insert(format!("'{}' is {}: {}", name, kind, e));
				}
			}
		}
		Err(first_error.unwrap_or_default())
	})
}

/// Names and kinds of the parameters every EVM transaction-condition expression can use.
pub fn evm_transaction_params() -> Vec<(String, String)> {
	EVM_TRANSACTION_PARAMS
		.iter()
		.map(|(n, k)| (n.to_string(), k.to_string()))
		.collect()
}

/// Which part of an EVM ABI a match condition refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvmAbiItem {
	Event,
	Function,
}

/// The `(name, kind)` parameters an EVM event or function condition is evaluated against, once
/// per contract: for each `(address, spec)` whose ABI defines `signature`, the inputs of that ABI
/// item, built the way the EVM filter builds them when it decodes a log or call from that
/// address. A contract that defines the signature with no inputs yields an empty list; a contract
/// that does not define it yields nothing, so an empty result means the schema is unknown.
pub fn evm_abi_schemas(
	specs: &[(&str, &ContractSpec)],
	item: EvmAbiItem,
	signature: &str,
) -> Vec<(String, Vec<(String, String)>)> {
	let mut schemas = Vec::new();
	for (address, spec) in specs {
		let ContractSpec::EVM(evm_spec) = spec else {
			continue;
		};
		let Ok(abi) = serde_json::from_slice::<JsonAbi>(evm_spec.to_string().as_bytes()) else {
			continue;
		};
		let same = |name: &str, types: Vec<String>| {
			evm_helpers::are_same_signature(&format!("{}({})", name, types.join(",")), signature)
		};
		let params: Option<Vec<(String, String)>> = match item {
			EvmAbiItem::Event => abi
				.events()
				.find(|e| {
					same(
						&e.name,
						e.inputs
							.iter()
							.map(|p| p.selector_type().to_string())
							.collect(),
					)
				})
				.map(|e| {
					e.inputs
						.iter()
						.map(|p| (p.name.clone(), p.ty.to_string()))
						.collect()
				}),
			EvmAbiItem::Function => abi
				.functions()
				.find(|f| {
					same(
						&f.name,
						f.inputs
							.iter()
							.map(|p| p.selector_type().to_string())
							.collect(),
					)
				})
				.map(|f| {
					f.inputs
						.iter()
						.map(|p| (p.name.clone(), p.ty.to_string()))
						.collect()
				}),
		};
		if let Some(params) = params {
			schemas.push((address.to_string(), params));
		}
	}
	schemas
}

#[cfg(test)]
mod tests {
	use super::*;

	fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
		pairs
			.iter()
			.map(|(n, k)| (n.to_string(), k.to_string()))
			.collect()
	}

	#[test]
	fn evm_expression_accepts_known_parameters_with_compatible_literals() {
		let transfer = params(&[("from", "address"), ("to", "address"), ("value", "uint256")]);
		for expr in [
			"value >= 1000000",
			"value > 0 AND to == '0x0000000000000000000000000000000000000001'",
			"from != '0x0000000000000000000000000000000000000001' OR value < 5",
		] {
			assert_eq!(validate_evm_expression(expr, &transfer), Ok(()), "{}", expr);
		}
	}

	#[test]
	fn evm_expression_rejects_an_unknown_parameter_in_any_branch() {
		let transfer = params(&[("from", "address"), ("to", "address"), ("value", "uint256")]);
		for expr in ["typo_amount >= 1", "value > 0 OR typo_amount >= 1"] {
			let err = validate_evm_expression(expr, &transfer).unwrap_err();
			assert!(err.contains("unknown parameter 'typo_amount'"), "{}", err);
			assert!(err.contains("available: from, to, value"), "{}", err);
		}
	}

	#[test]
	fn evm_expression_rejects_a_literal_or_operator_the_kind_never_accepts() {
		let transfer = params(&[("to", "address"), ("value", "uint256"), ("ok", "bool")]);
		for expr in ["value >= 'abc'", "to > 5", "ok == 'maybe'"] {
			assert!(
				validate_evm_expression(expr, &transfer).is_err(),
				"{} should be rejected",
				expr
			);
		}
	}

	#[test]
	fn evm_expression_accepts_when_any_kind_of_a_shared_name_fits() {
		let shared = params(&[("amount", "address"), ("amount", "uint256")]);
		assert_eq!(validate_evm_expression("amount > 5", &shared), Ok(()));
	}

	#[test]
	fn evm_expression_checks_only_the_name_of_structured_or_accessor_conditions() {
		let structured = params(&[("ids", "uint256[]"), ("info", "tuple")]);
		assert_eq!(
			validate_evm_expression("ids contains 5", &structured),
			Ok(())
		);
		assert_eq!(
			validate_evm_expression("info.amount > 5", &structured),
			Ok(())
		);
		assert!(validate_evm_expression("other[0] > 5", &structured).is_err());
	}

	#[test]
	fn evm_transaction_params_cover_the_documented_fields() {
		let names: Vec<String> = evm_transaction_params()
			.into_iter()
			.map(|(n, _)| n)
			.collect();
		for field in [
			"value",
			"from",
			"to",
			"hash",
			"gas_price",
			"input",
			"gas_used",
		] {
			assert!(names.iter().any(|n| n == field), "missing {}", field);
		}
	}

	fn erc20_spec() -> ContractSpec {
		let abi = serde_json::json!([
			{"type": "event", "name": "Transfer", "anonymous": false, "inputs": [
				{"name": "from", "type": "address", "indexed": true},
				{"name": "to", "type": "address", "indexed": true},
				{"name": "value", "type": "uint256", "indexed": false}
			]},
			{"type": "function", "name": "transfer", "stateMutability": "nonpayable",
			 "inputs": [{"name": "recipient", "type": "address"}, {"name": "amount", "type": "uint256"}],
			 "outputs": [{"name": "", "type": "bool"}]}
		]);
		ContractSpec::EVM(serde_json::from_value(abi).unwrap())
	}

	#[test]
	fn evm_abi_schemas_reads_each_contract_definition_separately() {
		let spec = erc20_spec();
		let renamed = ContractSpec::EVM(
			serde_json::from_value(serde_json::json!([{"type": "event", "name": "Transfer",
				"anonymous": false, "inputs": [
				{"name": "src", "type": "address", "indexed": true},
				{"name": "dst", "type": "address", "indexed": true},
				{"name": "amount", "type": "uint256", "indexed": false}
			]}, {"type": "event", "name": "Paused", "anonymous": false, "inputs": []}]))
			.unwrap(),
		);
		let specs = [("0xaa", &spec), ("0xbb", &renamed)];

		assert_eq!(
			evm_abi_schemas(
				&specs,
				EvmAbiItem::Event,
				"Transfer(address, address, uint256)"
			),
			vec![
				(
					"0xaa".to_string(),
					params(&[("from", "address"), ("to", "address"), ("value", "uint256")])
				),
				(
					"0xbb".to_string(),
					params(&[
						("src", "address"),
						("dst", "address"),
						("amount", "uint256")
					])
				),
			]
		);
		assert_eq!(
			evm_abi_schemas(&specs, EvmAbiItem::Function, "transfer(address,uint256)"),
			vec![(
				"0xaa".to_string(),
				params(&[("recipient", "address"), ("amount", "uint256")])
			)]
		);
		// Known with no inputs, versus not defined anywhere
		assert_eq!(
			evm_abi_schemas(&specs, EvmAbiItem::Event, "Paused()"),
			vec![("0xbb".to_string(), vec![])]
		);
		assert!(evm_abi_schemas(
			&specs,
			EvmAbiItem::Event,
			"Approval(address,address,uint256)"
		)
		.is_empty());
	}

	#[test]
	fn evm_expression_on_a_parameterless_item_names_no_parameters() {
		let err = validate_evm_expression("value > 1", &[]).unwrap_err();
		assert!(err.contains("available: none"), "{}", err);
	}
}
