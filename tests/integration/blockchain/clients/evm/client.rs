use crate::integration::mocks::{
	create_evm_test_network_with_urls, create_evm_valid_server_mock_network_response,
	MockEVMTransportClient, MockEvmClientTrait,
};
use alloy::{
	consensus::{Receipt, ReceiptEnvelope, ReceiptWithBloom},
	primitives::{Address, B256, U64},
	rpc::types::{BlockTransactions, Header},
};
use mockall::predicate;
use mockito::Server;
use openzeppelin_monitor::{
	models::{BlockType, EVMBlock, EVMReceiptLog, EVMTransactionReceipt},
	services::blockchain::{
		BlockChainClient, BlockchainTransport, EvmClient, EvmClientTrait, FetchStreamKind,
		TransportError,
	},
};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn test_get_transaction_receipt() {
	let mut mock = MockEvmClientTrait::<MockEVMTransportClient>::new();

	let expected_receipt = EVMTransactionReceipt::from(alloy::rpc::types::TransactionReceipt {
		inner: ReceiptEnvelope::Legacy(ReceiptWithBloom {
			receipt: Receipt::default(),
			logs_bloom: Default::default(),
		}),
		transaction_hash: B256::ZERO,
		transaction_index: Some(0),
		block_hash: Some(B256::ZERO),
		block_number: Some(0),
		gas_used: 0,
		effective_gas_price: 0,
		blob_gas_used: None,
		blob_gas_price: None,
		from: Address::ZERO,
		to: Some(Address::ZERO),
		contract_address: None,
	});

	mock.expect_get_transaction_receipt()
		.with(predicate::eq("0x123".to_string()))
		.times(1)
		.returning(move |_| Ok(expected_receipt.clone()));

	let result = mock.get_transaction_receipt("0x123".to_string()).await;
	assert!(result.is_ok());
	assert_eq!(result.unwrap().transaction_hash, B256::ZERO);
}

#[tokio::test]
async fn test_get_logs_for_blocks() {
	let mut mock = MockEvmClientTrait::<MockEVMTransportClient>::new();
	let expected_logs = vec![EVMReceiptLog {
		address: Default::default(),
		topics: vec![],
		data: vec![].into(),
		block_number: Some(U64::from(1)),
		block_hash: None,
		transaction_hash: None,
		transaction_index: None,
		log_index: None,
		transaction_log_index: None,
		log_type: None,
		removed: None,
	}];

	mock.expect_get_logs_for_blocks()
		.with(
			predicate::eq(1u64),
			predicate::eq(2u64),
			predicate::eq(Some(vec!["0x123".to_string()])),
		)
		.times(1)
		.returning(move |_, _, _| Ok(expected_logs.clone()));

	let result = mock
		.get_logs_for_blocks(1, 2, Some(vec!["0x123".to_string()]))
		.await;
	assert!(result.is_ok());
	assert_eq!(result.unwrap().len(), 1);
}

#[tokio::test]
async fn test_get_latest_block_number() {
	let mut mock = MockEvmClientTrait::<MockEVMTransportClient>::new();
	mock.expect_get_latest_block_number()
		.times(1)
		.returning(|| Ok(100u64));

	let result = mock.get_latest_block_number().await;
	assert!(result.is_ok());
	assert_eq!(result.unwrap(), 100u64);
}

#[tokio::test]
async fn test_get_blocks() {
	let mut mock = MockEvmClientTrait::<MockEVMTransportClient>::new();

	let block = BlockType::EVM(Box::new(EVMBlock::from(alloy::rpc::types::Block {
		header: Header {
			inner: alloy::consensus::Header {
				number: 1,
				..Default::default()
			},
			hash: B256::ZERO,
			total_difficulty: None,
			size: None,
		},
		uncles: vec![],
		transactions: BlockTransactions::default(),
		withdrawals: None,
	})));

	let blocks = vec![block];

	mock.expect_get_blocks()
		.with(predicate::eq(1u64), predicate::eq(Some(2u64)))
		.times(1)
		.returning(move |_, _| Ok(blocks.clone()));

	let result = mock.get_blocks(1, Some(2)).await;
	assert!(result.is_ok());
	let blocks = result.unwrap();
	assert_eq!(blocks.len(), 1);
	match &blocks[0] {
		BlockType::EVM(block) => assert_eq!(block.number, Some(U64::from(1))),
		_ => panic!("Expected EVM block"),
	}
}

/// Chain at height `head` with one log, in block 103. Answers like an Avalanche node: null for a
/// block past its head, an empty list for logs past it. Clones share the recorded requests.
#[derive(Clone)]
struct FakeChain {
	head: u64,
	requests: Arc<Mutex<Vec<String>>>,
}

impl FakeChain {
	fn new(head: u64) -> Self {
		Self {
			head,
			requests: Arc::default(),
		}
	}
}

#[async_trait::async_trait]
impl BlockchainTransport for FakeChain {
	async fn get_current_url(&self) -> String {
		String::new()
	}

	async fn send_raw_request<P>(
		&self,
		method: &str,
		params: Option<P>,
	) -> Result<Value, TransportError>
	where
		P: Into<Value> + Send + Clone,
	{
		let params: Value = params.unwrap().into();
		let number = |v: &Value| {
			u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
		};
		if method == "eth_getLogs" {
			let (from, to) = (
				number(&params[0]["fromBlock"]),
				number(&params[0]["toBlock"]),
			);
			assert_eq!(params[0]["address"], json!(["0xabc"]));
			self.requests
				.lock()
				.unwrap()
				.push(format!("logs {from}-{to}"));
			let log = json!({"address": Address::ZERO, "topics": [], "data": "0x", "blockNumber": "0x67"});
			let found = (from..=to.min(self.head)).contains(&103);
			return Ok(json!({ "result": if found { vec![log] } else { vec![] } }));
		}
		let requested = number(&params[0]);
		self.requests
			.lock()
			.unwrap()
			.push(format!("block {requested}"));
		if requested > self.head {
			return Ok(json!({ "result": null }));
		}
		let mut block = EVMBlock::default();
		block.0.number = Some(U64::from(requested));
		Ok(json!({ "result": block }))
	}

	fn update_endpoint_manager_client(
		&mut self,
		_: ClientWithMiddleware,
	) -> Result<(), anyhow::Error> {
		Ok(())
	}
}

#[tokio::test]
async fn test_log_addresses_fetch_only_blocks_with_logs_and_the_newest() {
	let chain = FakeChain::new(120);
	let result = EvmClient::new_with_transport(chain.clone())
		.with_log_addresses(vec!["0xabc".to_string()])
		.get_blocks_with_meta(100, Some(120))
		.await
		.unwrap();

	let numbers: Vec<_> = result.blocks.iter().map(|b| b.number().unwrap()).collect();
	assert_eq!(numbers, vec![103, 120]);
	assert_eq!(result.stream_kind, FetchStreamKind::Sparse);
	assert_eq!(
		*chain.requests.lock().unwrap(),
		["block 120", "logs 100-109", "logs 110-119", "block 103"]
	);
}

#[tokio::test]
async fn test_log_addresses_fail_the_range_when_the_node_is_behind() {
	let chain = FakeChain::new(102);
	let result = EvmClient::new_with_transport(chain.clone())
		.with_log_addresses(vec!["0xabc".to_string()])
		.get_blocks_with_meta(100, Some(105))
		.await;

	assert!(result.is_err());
	assert_eq!(*chain.requests.lock().unwrap(), ["block 105"]);
}

#[tokio::test]
async fn test_block_logs_are_requested_by_hash() {
	let mut block = EVMBlock::default();
	block.0.hash = Some(B256::repeat_byte(1));
	let mut transport = MockEVMTransportClient::new();
	transport
		.expect_send_raw_request()
		.withf(|method, params| {
			method == "eth_getLogs"
				&& *params == Some(vec![json!({ "blockHash": B256::repeat_byte(1) })])
		})
		.once()
		.returning(|_, _| Ok(json!({ "result": [] })));

	let logs = EvmClient::new_with_transport(transport)
		.get_logs_for_block(&block)
		.await
		.unwrap();
	assert!(logs.is_empty());
}

#[tokio::test]
async fn test_without_log_addresses_every_block_is_fetched() {
	let chain = FakeChain::new(120);
	let result = EvmClient::new_with_transport(chain.clone())
		.get_blocks_with_meta(100, Some(102))
		.await
		.unwrap();

	assert_eq!(result.blocks.len(), 3);
	assert_eq!(result.stream_kind, FetchStreamKind::Dense);
	assert_eq!(
		*chain.requests.lock().unwrap(),
		["block 100", "block 101", "block 102"]
	);
}

#[tokio::test]
async fn test_new_client() {
	let mut server = Server::new_async().await;

	let mock = create_evm_valid_server_mock_network_response(&mut server);
	// Create a test network
	let network = create_evm_test_network_with_urls(vec![&server.url()]);

	// Test successful client creation
	let result = EvmClient::new(&network).await;
	assert!(result.is_ok(), "Client creation should succeed");
	mock.assert();
}
