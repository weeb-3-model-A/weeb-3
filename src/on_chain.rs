use std::str::FromStr;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use wasm_bindgen::JsError;
use web3::{
    transports::eip_1193::{Eip1193, Provider},
    types::{Address, H256, TransactionReceipt, U256},
};

use crate::{
    PrivateKeySigner,
    conventions::keccak256,
    network_profile::{NetworkMode, active_profile},
    on_chain_conventions::{
        ChainContract, abi_bool, abi_uint, address_word, confirmed_call, uint_word,
    },
};

#[derive(Clone, Debug)]
pub struct Cheque {
    pub chequebook: Address,
    pub beneficiary: Address,
    pub cumulative_payout: U256,
}

pub struct ChequeSigner {
    wallet: PrivateKeySigner,
    chain_id: U256,
}

impl ChequeSigner {
    pub fn new(wallet: PrivateKeySigner, chain_id: u64) -> Self {
        Self {
            wallet,
            chain_id: U256::from(chain_id),
        }
    }

    fn domain_separator(&self) -> [u8; 32] {
        let mut words = [
            keccak256(b"EIP712Domain(string name,string version,uint256 chainId)"),
            keccak256(b"Chequebook"),
            keccak256(b"1.0"),
            [0; 32],
        ];
        self.chain_id.to_big_endian(&mut words[3]);
        keccak256(words.as_flattened())
    }

    fn cheque_struct_hash(&self, cheque: &Cheque) -> [u8; 32] {
        let mut words = [[0; 32]; 4];
        words[0] =
            keccak256(b"Cheque(address chequebook,address beneficiary,uint256 cumulativePayout)");
        words[1][12..].copy_from_slice(cheque.chequebook.as_bytes());
        words[2][12..].copy_from_slice(cheque.beneficiary.as_bytes());
        cheque.cumulative_payout.to_big_endian(&mut words[3]);
        keccak256(words.as_flattened())
    }

    fn digest(&self, cheque: &Cheque) -> [u8; 32] {
        let domain_separator = self.domain_separator();
        let struct_hash = self.cheque_struct_hash(cheque);
        let mut buf = [0u8; 66];
        buf[..2].copy_from_slice(&[0x19, 0x01]);
        buf[2..34].copy_from_slice(&domain_separator);
        buf[34..].copy_from_slice(&struct_hash);
        keccak256(&buf)
    }

    pub fn sign(&self, cheque: &Cheque) -> Option<Vec<u8>> {
        self.wallet
            .sign_hash_sync(&self.digest(cheque))
            .ok()
            .map(|signature| signature.to_vec())
    }
}

pub struct ChequebookClient {
    signer: ChequeSigner,
    chequebook: Address,
}

impl ChequebookClient {
    pub fn new(chequebook: Address, wallet: PrivateKeySigner, chain_id: u64) -> Self {
        Self {
            signer: ChequeSigner::new(wallet, chain_id),
            chequebook,
        }
    }

    pub fn prepare_emit_cheque_bytes(
        &self,
        beneficiary: Address,
        cumulative_payout: U256,
    ) -> Option<Vec<u8>> {
        let cheque = Cheque {
            chequebook: self.chequebook,
            beneficiary,
            cumulative_payout,
        };

        let signature = BASE64.encode(self.signer.sign(&cheque)?);
        Some(
            format!(
                r#"{{"Chequebook":"{:#x}","Beneficiary":"{:#x}","CumulativePayout":{},"Signature":"{}"}}"#,
                cheque.chequebook, cheque.beneficiary, cheque.cumulative_payout, signature
            )
            .into_bytes(),
        )
    }
}

const BATCH_CREATED_TOPIC: &str =
    "9b088e2c89b322a3c1d81515e1c88db3d386d022926f0e2d0b9b5813b7413d58";

use crate::postage::{self as batch, BUCKET_DEPTH};

fn select_network_address(mainnet: &'static str, testnet: &'static str) -> &'static str {
    match active_profile().mode {
        NetworkMode::Mainnet => mainnet,
        NetworkMode::Testnet => testnet,
    }
}

fn select_postage_contract_addr() -> &'static str {
    select_network_address(
        "45a1502382541Cd610CC9068e88727426b696293",
        "cdfdC3752caaA826fE62531E0000C40546eC56A6",
    )
}

fn select_token_contract_addr() -> &'static str {
    select_network_address(
        "dBF3Ea6F5beE45c02255B2c26a16F300502F68da",
        "543dDb01Ba47acB11de34891cD86B675F04840db",
    )
}

fn select_price_oracle_addr() -> &'static str {
    select_network_address(
        "A57A50a831B31c904A770edBCb706E03afCdbd94",
        "1814e9b3951Df0CB8e12b2bB99c5594514588936",
    )
}

fn select_chequebook_factory_addr() -> &'static str {
    select_network_address(
        "c2d5a532cf69aa9a1378737d8ccdef884b6e7420",
        "0fF044F6bB4F684a5A149B46D7eC03ea659F98A1",
    )
}

pub type Web3Inst = web3::Web3<Eip1193>;
pub type PostageContract = ChainContract;
pub type TokenContract = ChainContract;
pub type ChequebookFactory = ChainContract;
pub type ChequebookContract = ChainContract;
pub type PriceOracleContract = ChainContract;

fn ensure_addr(s: &str) -> Result<Address, JsError> {
    Address::from_str(s).map_err(|_| JsError::new("Invalid address constant"))
}

fn provider_from_window() -> Result<Provider, JsError> {
    match Provider::default() {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(JsError::new(
            "No EIP-1193 provider (window.ethereum) available",
        )),
        Err(e) => Err(JsError::new(&format!(
            "Failed to initialize EIP-1193 provider: {e:?}"
        ))),
    }
}

pub fn web3() -> Result<Web3Inst, JsError> {
    let prov = provider_from_window()?;
    Ok(web3::Web3::new(Eip1193::new(prov)))
}

async fn ensure_wallet_chain(w3: &Web3Inst) -> Result<(), JsError> {
    let profile = active_profile();
    let chain_id = w3
        .eth()
        .chain_id()
        .await
        .map_err(|error| JsError::new(&format!("chain_id failed: {error:?}")))?;
    if chain_id == U256::from(profile.wallet_chain_id) {
        Ok(())
    } else {
        Err(JsError::new(&format!(
            "Wrong network. Please switch wallet to chain {} for {:?}.",
            profile.wallet_chain_id, profile.mode
        )))
    }
}

pub fn postage_contract(w3: &Web3Inst) -> Result<PostageContract, JsError> {
    Ok(ChainContract::new(
        w3.eth(),
        ensure_addr(select_postage_contract_addr())?,
    ))
}

pub fn token_contract(w3: &Web3Inst) -> Result<TokenContract, JsError> {
    Ok(ChainContract::new(
        w3.eth(),
        ensure_addr(select_token_contract_addr())?,
    ))
}

pub fn chequebook_factory(w3: &Web3Inst) -> Result<ChequebookFactory, JsError> {
    Ok(ChainContract::new(
        w3.eth(),
        ensure_addr(select_chequebook_factory_addr())?,
    ))
}

pub fn chequebook_contract(w3: &Web3Inst, addr: Address) -> Result<ChequebookContract, JsError> {
    Ok(ChainContract::new(w3.eth(), addr))
}

pub async fn last_price(postage: &PostageContract) -> Result<U256, JsError> {
    let (method, args) = batch::PRICE;
    postage
        .uint(method, &args)
        .await
        .map_err(|e| JsError::new(&format!("lastPrice() failed: {e}")))
}

pub async fn expired_batches_exist(postage: &PostageContract) -> Result<bool, JsError> {
    postage
        .query("expiredBatchesExist()", &[])
        .await
        .and_then(|bytes| abi_bool(&bytes))
        .map_err(|e| JsError::new(&format!("expiredBatchesExist() failed: {e}")))
}

pub async fn get_batch_validity(contract: &PostageContract, batch_id: &[u8]) -> U256 {
    let Ok(batch_id): Result<[u8; 32], _> = batch_id.try_into() else {
        return U256::zero();
    };

    let (method, args) = batch::remaining(batch_id);
    contract.uint(method, &args).await.unwrap_or_default()
}

pub fn parse_batch_id_from_receipt(receipt: &TransactionReceipt) -> Option<Vec<u8>> {
    let topic = H256::from_str(BATCH_CREATED_TOPIC).ok()?;
    let contract = Address::from_str(select_postage_contract_addr()).ok()?;

    for log in receipt.logs.iter() {
        if log.topics.first() == Some(&topic)
            && log.address == contract
            && let Some(batch_topic) = log.topics.get(1)
        {
            return Some(batch_topic.as_bytes().to_vec());
        }
    }
    None
}

pub(crate) async fn payer_balance(token: &TokenContract, payer: Address) -> Result<U256, String> {
    let (method, args) = batch::balance(address_word(payer));
    token.uint(method, &args).await
}

pub fn buckets_for_depth(depth: u8) -> u32 {
    if depth < BUCKET_DEPTH {
        0
    } else {
        1u32 << (depth as u32 - BUCKET_DEPTH as u32)
    }
}

pub async fn buy_postage_batch_with_payer(
    validity_days: u64,
    depth: u8,
    owner: Address,
    payer: Address,
) -> Result<BatchPurchaseResult, JsError> {
    let web3 = web3()?;
    ensure_wallet_chain(&web3).await?;

    let postage = postage_contract(&web3)?;
    let token = token_contract(&web3)?;

    let current_price = last_price(&postage).await?;
    let funding = batch::funding(current_price, U256::zero(), validity_days, depth)
        .ok_or_else(|| JsError::new("Postage cost overflow"))?;
    let approval = funding.total;

    let bzz_balance = payer_balance(&token, payer)
        .await
        .map_err(|e| JsError::new(&format!("balanceOf() failed: {e}")))?;
    if bzz_balance < approval {
        return Err(JsError::new(&format!(
            "Insufficient {}. Need {}, have {}. Reduce depth/validity or top up.",
            active_profile().bzz_symbol,
            approval,
            bzz_balance
        )));
    }

    while expired_batches_exist(&postage).await? {
        let transaction = postage
            .transaction(
                "expireLimited(uint256)",
                &[uint_word(5u64.into())],
                payer,
                Some(200_000),
            )
            .await;
        let _ = postage
            .eth
            .send_transaction(transaction)
            .await
            .map_err(|e| JsError::new(&format!("expireLimited() failed: Api error: {e}")))?;
    }

    let spender = ensure_addr(select_postage_contract_addr())?;
    let (method, args) = batch::approve(address_word(spender), approval);
    let approve_receipt = confirmed_call(&token, method, &args, payer, Some(100_000)).await?;

    let nonce_rand: [u8; 32] = crate::random_encryption_key()
        .try_into()
        .map_err(|_| JsError::new("nonce gen"))?;
    // Native Weeb-3 purchases retain their existing mutable policy.
    let (method, parameters) = batch::create(
        address_word(owner),
        funding.initial,
        depth,
        nonce_rand,
        false,
    );
    let create_receipt =
        confirmed_call(&postage, method, &parameters, payer, Some(1_500_000)).await?;

    let batch_id = parse_batch_id_from_receipt(&create_receipt)
        .ok_or_else(|| JsError::new("BatchCreated event not found in receipt"))?;

    Ok(BatchPurchaseResult {
        approve_tx: approve_receipt.transaction_hash,
        create_tx: create_receipt.transaction_hash,
        batch_id,
        last_price: current_price,
        bucket_limit: buckets_for_depth(depth),
    })
}

#[derive(Debug, Clone)]
pub struct BatchPurchaseResult {
    pub approve_tx: H256,
    pub create_tx: H256,
    pub batch_id: Vec<u8>,
    pub last_price: U256,
    pub bucket_limit: u32,
}

pub fn parse_chequebook_address_from_receipt(receipt: &TransactionReceipt) -> Option<Address> {
    let topic_bytes = keccak256(b"SimpleSwapDeployed(address)");
    let topic = H256::from_slice(topic_bytes.as_slice());
    let factory = Address::from_str(select_chequebook_factory_addr()).ok()?;

    for log in receipt.logs.iter() {
        if log.address == factory && log.topics.first() == Some(&topic) {
            let data = log.data.0.as_slice();
            if data.len() >= 32 {
                let addr_bytes = &data[12..32];
                return Some(Address::from_slice(addr_bytes));
            }
        }
    }
    None
}

pub async fn chequebook_balance(w3: &Web3Inst, chequebook_addr: Address) -> Result<U256, JsError> {
    let contract = chequebook_contract(w3, chequebook_addr)?;
    contract
        .uint("balance()", &[])
        .await
        .map_err(|e| JsError::new(&format!("balance() failed: {e}")))
}

pub async fn deposit_to_chequebook(
    token: &TokenContract,
    chequebook: Address,
    from: Address,
    amount: U256,
) -> Result<TransactionReceipt, JsError> {
    confirmed_call(
        token,
        "transfer(address,uint256)",
        &[address_word(chequebook), uint_word(amount)],
        from,
        None,
    )
    .await
}

#[derive(Debug, Clone)]
pub struct ChequebookDeploymentResult {
    pub tx: H256,
    pub chequebook: Address,
}

pub async fn deploy_chequebook_with_payer(
    issuer: Address,
    payer: Address,
) -> Result<ChequebookDeploymentResult, JsError> {
    let web3 = web3()?;
    ensure_wallet_chain(&web3).await?;

    let factory = chequebook_factory(&web3)?;

    let salt: [u8; 32] = crate::random_encryption_key()
        .try_into()
        .map_err(|_| JsError::new("nonce gen"))?;

    let receipt = confirmed_call(
        &factory,
        "deploySimpleSwap(address,uint256,bytes32)",
        &[address_word(issuer), [0; 32], salt],
        payer,
        Some(175_000),
    )
    .await?;

    let chequebook = parse_chequebook_address_from_receipt(&receipt)
        .ok_or_else(|| JsError::new("SimpleSwapDeployed event not found in receipt"))?;

    Ok(ChequebookDeploymentResult {
        tx: receipt.transaction_hash,
        chequebook,
    })
}

fn price_oracle_contract(w3: &Web3Inst) -> Result<PriceOracleContract, JsError> {
    Ok(ChainContract::new(
        w3.eth(),
        ensure_addr(select_price_oracle_addr())?,
    ))
}

pub async fn get_price_from_oracle() -> Option<(U256, U256)> {
    crate::secure_vault::worker_price_oracle().await
}

pub(crate) async fn get_price_from_oracle_in_window() -> Option<(U256, U256)> {
    let web3 = web3().ok()?;
    let oracle = price_oracle_contract(&web3).ok()?;
    let bytes = oracle.query("getPrice()", &[]).await.ok()?;
    let price = abi_uint(&bytes, 0).ok()?;
    let deduction = abi_uint(&bytes, 32).ok()?;
    (!price.is_zero()).then_some((price, deduction))
}
