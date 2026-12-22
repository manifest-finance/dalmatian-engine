//! EVM-compatible blockchain client implementation.
//!
//! This module provides functionality to interact with Ethereum and other EVM-compatible
//! blockchains, supporting operations like block retrieval, transaction receipt lookup,
//! and log filtering.

use std::{collections::BTreeSet, marker::PhantomData};

use anyhow::Context;
use async_trait::async_trait;
use futures::{future::try_join_all, stream, StreamExt, TryStreamExt};
use serde_json::json;
use tracing::instrument;

use crate::{
	models::{BlockType, EVMBlock, EVMReceiptLog, EVMTransactionReceipt, Network},
	services::{
		blockchain::{
			client::{BlockChainClient, BlockFetchResult, FetchStreamKind},
			transports::{BlockchainTransport, EVMTransportClient},
			BlockFilterFactory,
		},
		filter::{evm_helpers::string_to_h256, EVMBlockFilter},
	},
};

/// Most blocks one `eth_getLogs` request may span. Providers cap it, so a long catch-up is split.
const LOG_SCAN_RANGE: u64 = 10;

/// Client implementation for Ethereum Virtual Machine (EVM) compatible blockchains
///
/// Provides high-level access to EVM blockchain data and operations through HTTP transport.
#[derive(Clone)]
pub struct EvmClient<T: Send + Sync + Clone> {
	/// The underlying HTTP transport client for RPC communication
	http_client: T,
	/// When not empty, only blocks with a log from one of these addresses are fetched
	log_addresses: Vec<String>,
}

impl<T: Send + Sync + Clone> EvmClient<T> {
	/// Creates a new EVM client instance with a specific transport client
	pub fn new_with_transport(http_client: T) -> Self {
		Self {
			http_client,
			log_addresses: Vec::new(),
		}
	}

	/// Fetch only the blocks that hold a log from one of `addresses`, plus the newest block of
	/// each range. Only valid when every monitor on the network needs an event to match.
	pub fn with_log_addresses(mut self, addresses: Vec<String>) -> Self {
		self.log_addresses = addresses;
		self
	}
}

impl EvmClient<EVMTransportClient> {
	/// Creates a new EVM client instance
	///
	/// # Arguments
	/// * `network` - Network configuration containing RPC endpoints and chain details
	///
	/// # Returns
	/// * `Result<Self, anyhow::Error>` - New client instance or connection error
	pub async fn new(network: &Network) -> Result<Self, anyhow::Error> {
		let client = EVMTransportClient::new(network).await?;
		Ok(Self::new_with_transport(client))
	}
}

impl<T: Send + Sync + Clone + BlockchainTransport> BlockFilterFactory<Self> for EvmClient<T> {
	type Filter = EVMBlockFilter<Self>;
	fn filter() -> Self::Filter {
		EVMBlockFilter {
			_client: PhantomData,
		}
	}
}

/// Extended functionality specific to EVM-compatible blockchains
#[async_trait]
pub trait EvmClientTrait: Sync {
	/// Retrieves a transaction receipt by its hash
	///
	/// # Arguments
	/// * `transaction_hash` - The hash of the transaction to look up
	///
	/// # Returns
	/// * `Result<TransactionReceipt, anyhow::Error>` - Transaction receipt or error
	async fn get_transaction_receipt(
		&self,
		transaction_hash: String,
	) -> Result<EVMTransactionReceipt, anyhow::Error>;

	/// Retrieves logs for a range of blocks
	///
	/// # Arguments
	/// * `from_block` - Starting block number
	/// * `to_block` - Ending block number
	/// * `addresses` - Optional list of addresses to filter logs by
	/// # Returns
	/// * `Result<Vec<Log>, anyhow::Error>` - Collection of matching logs or error
	async fn get_logs_for_blocks(
		&self,
		from_block: u64,
		to_block: u64,
		addresses: Option<Vec<String>>,
	) -> Result<Vec<EVMReceiptLog>, anyhow::Error>;

	/// Retrieves every log of one block
	async fn get_logs_for_block(
		&self,
		block: &EVMBlock,
	) -> Result<Vec<EVMReceiptLog>, anyhow::Error> {
		let number = block.number.unwrap_or_default().to::<u64>();
		self.get_logs_for_blocks(number, number, None).await
	}
}

#[async_trait]
impl<T: Send + Sync + Clone + BlockchainTransport> EvmClientTrait for EvmClient<T> {
	/// Retrieves a transaction receipt by hash with proper error handling
	#[instrument(skip(self), fields(transaction_hash))]
	async fn get_transaction_receipt(
		&self,
		transaction_hash: String,
	) -> Result<EVMTransactionReceipt, anyhow::Error> {
		let hash = string_to_h256(&transaction_hash)
			.map_err(|e| anyhow::anyhow!("Invalid transaction hash: {}", e))?;

		let params = json!([format!("0x{:x}", hash)])
			.as_array()
			.with_context(|| "Failed to create JSON-RPC params array")?
			.to_vec();

		let response = self
			.http_client
			.send_raw_request(
				"eth_getTransactionReceipt",
				Some(serde_json::Value::Array(params)),
			)
			.await
			.with_context(|| format!("Failed to get transaction receipt: {}", transaction_hash))?;

		// Extract the "result" field from the JSON-RPC response
		let receipt_data = response
			.get("result")
			.with_context(|| "Missing 'result' field")?;

		// Handle null response case
		if receipt_data.is_null() {
			return Err(anyhow::anyhow!("Transaction receipt not found"));
		}

		Ok(serde_json::from_value(receipt_data.clone())
			.with_context(|| "Failed to parse transaction receipt")?)
	}

	/// Retrieves logs within the specified block range
	///
	/// # Arguments
	/// * `from_block` - Starting block number
	/// * `to_block` - Ending block number
	/// * `addresses` - Optional list of addresses to filter logs by
	/// # Returns
	/// * `Result<Vec<EVMReceiptLog>, anyhow::Error>` - Collection of matching logs or error
	#[instrument(skip(self), fields(from_block, to_block))]
	async fn get_logs_for_blocks(
		&self,
		from_block: u64,
		to_block: u64,
		addresses: Option<Vec<String>>,
	) -> Result<Vec<EVMReceiptLog>, anyhow::Error> {
		// Convert parameters to JSON-RPC format
		let params = json!([{
			"fromBlock": format!("0x{:x}", from_block),
			"toBlock": format!("0x{:x}", to_block),
			"address": addresses
		}])
		.as_array()
		.with_context(|| "Failed to create JSON-RPC params array")?
		.to_vec();

		let response = self
			.http_client
			.send_raw_request("eth_getLogs", Some(params))
			.await
			.with_context(|| {
				format!(
					"Failed to get logs for blocks: {} - {}",
					from_block, to_block
				)
			})?;

		// Extract the "result" field from the JSON-RPC response
		let logs_data = response
			.get("result")
			.with_context(|| "Missing 'result' field")?;

		// Parse the response into the expected type
		Ok(serde_json::from_value(logs_data.clone()).with_context(|| "Failed to parse logs")?)
	}

	/// Asks by block hash: a node that does not have the block answers with an error, where a
	/// query by number can answer with an empty list.
	#[instrument(skip_all)]
	async fn get_logs_for_block(
		&self,
		block: &EVMBlock,
	) -> Result<Vec<EVMReceiptLog>, anyhow::Error> {
		let hash = block.hash.with_context(|| "Block without a hash")?;
		let response = self
			.http_client
			.send_raw_request("eth_getLogs", Some(vec![json!({ "blockHash": hash })]))
			.await
			.with_context(|| format!("Failed to get logs for block {}", hash))?;
		let logs_data = response
			.get("result")
			.with_context(|| "Missing 'result' field")?;

		Ok(serde_json::from_value(logs_data.clone()).with_context(|| "Failed to parse logs")?)
	}
}

#[async_trait]
impl<T: Send + Sync + Clone + BlockchainTransport> BlockChainClient for EvmClient<T> {
	/// Retrieves the latest block number with retry functionality
	#[instrument(skip(self))]
	async fn get_latest_block_number(&self) -> Result<u64, anyhow::Error> {
		let response = self
			.http_client
			.send_raw_request::<serde_json::Value>("eth_blockNumber", None)
			.await
			.with_context(|| "Failed to get latest block number")?;

		// Extract the "result" field from the JSON-RPC response
		let hex_str = response
			.get("result")
			.and_then(|v| v.as_str())
			.ok_or_else(|| anyhow::anyhow!("Missing 'result' field"))?;

		// Parse hex string to u64
		u64::from_str_radix(hex_str.trim_start_matches("0x"), 16)
			.map_err(|e| anyhow::anyhow!("Failed to parse block number: {}", e))
	}

	/// Retrieves blocks within the specified range with retry functionality
	///
	/// # Note
	/// If end_block is None, only the start_block will be retrieved
	#[instrument(skip(self), fields(start_block, end_block))]
	async fn get_blocks(
		&self,
		start_block: u64,
		end_block: Option<u64>,
	) -> Result<Vec<BlockType>, anyhow::Error> {
		stream::iter(start_block..=end_block.unwrap_or(start_block))
			.map(|block_number| {
				let params = json!([
					format!("0x{:x}", block_number),
					true // include full transaction objects
				]);
				let client = self.http_client.clone();

				async move {
					let response = client
						.send_raw_request("eth_getBlockByNumber", Some(params))
						.await
						.with_context(|| format!("Failed to get block: {}", block_number))?;

					let block_data = response
						.get("result")
						.ok_or_else(|| anyhow::anyhow!("Missing 'result' field"))?;

					if block_data.is_null() {
						return Err(anyhow::anyhow!("Block not found"));
					}

					let block: EVMBlock = serde_json::from_value(block_data.clone())
						.map_err(|e| anyhow::anyhow!("Failed to parse block: {}", e))?;

					Ok(BlockType::EVM(Box::new(block)))
				}
			})
			.buffered(32)
			.try_collect()
			.await
	}

	/// With log addresses set, fetches the newest block of the range and the blocks that hold a
	/// log from one of them. Any failed request fails the whole range, so it is retried.
	async fn get_blocks_with_meta(
		&self,
		start_block: u64,
		end_block: Option<u64>,
	) -> Result<BlockFetchResult, anyhow::Error> {
		if self.log_addresses.is_empty() {
			return Ok(BlockFetchResult {
				blocks: self.get_blocks(start_block, end_block).await?,
				failed_blocks: Vec::new(),
				stream_kind: FetchStreamKind::Dense,
			});
		}

		// The newest block goes first: a node that has not reached it answers null here, which
		// fails the range, but would answer eth_getLogs with an empty list.
		let end_block = end_block.unwrap_or(start_block);
		let newest = self.get_blocks(end_block, None).await?;

		let scans = (start_block..end_block)
			.step_by(LOG_SCAN_RANGE as usize)
			.map(|from| {
				let to = (from + LOG_SCAN_RANGE - 1).min(end_block - 1);
				self.get_logs_for_blocks(from, to, Some(self.log_addresses.clone()))
			});
		let mut block_numbers = BTreeSet::new();
		for log in try_join_all(scans).await?.into_iter().flatten() {
			let number = log
				.block_number
				.with_context(|| "Log without a block number")?;
			block_numbers.insert(number.to::<u64>());
		}

		let mut blocks = Vec::new();
		for number in block_numbers {
			blocks.extend(self.get_blocks(number, None).await?);
		}
		blocks.extend(newest);

		Ok(BlockFetchResult {
			blocks,
			failed_blocks: Vec::new(),
			stream_kind: FetchStreamKind::Sparse,
		})
	}
}
