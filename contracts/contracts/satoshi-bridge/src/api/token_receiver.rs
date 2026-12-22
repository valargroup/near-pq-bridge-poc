use crate::near_expect::NearExpect;
use crate::{psbt_wrapper::PsbtWrapper, *};
use near_contract_standards::fungible_token::receiver::FungibleTokenReceiver;
use near_plugins::pause;

pub const GAS_FOR_FT_ON_TRANSFER_CALL_BACK: Gas = Gas::from_tgas(100);
pub const PUBLIC_WITHDRAW_FEATURE: &str = "public_withdraw";

#[near(serializers = [json])]
pub enum TokenReceiverMessage {
    DepositProtocolFee,
    // Here is the withdraw message structure that will be sent from user or dApp to the btc/zcash connector
    Withdraw {
        target_btc_address: String,
        input: Vec<OutPoint>,
        output: Vec<TxOut>,
        max_gas_fee: Option<U128>,
        chain_specific_data: Option<ChainSpecificData>,
    },
}

#[near]
impl FungibleTokenReceiver for Contract {
    #[pause(except(roles(Role::DAO)))]
    fn ft_on_transfer(
        &mut self,
        sender_id: AccountId,
        amount: U128,
        msg: String,
    ) -> PromiseOrValue<U128> {
        let amount = amount.into();
        require!(
            amount >= self.internal_config().min_withdraw_amount,
            "Invalid amount"
        );
        let message = serde_json::from_str::<TokenReceiverMessage>(&msg).near_expect("INVALID MSG");
        let token_id = env::predecessor_account_id();
        require!(
            token_id == self.internal_config().nbtc_account_id,
            "Invalid token_id"
        );
        match message {
            TokenReceiverMessage::DepositProtocolFee => {
                self.data_mut().acc_collected_protocol_fee += amount;
                self.data_mut().cur_available_protocol_fee += amount;
                Event::DepositProtocolFee {
                    account_id: &sender_id,
                    amount: U128(amount),
                }
                .emit();
                PromiseOrValue::Value(U128(0))
            }
            TokenReceiverMessage::Withdraw {
                target_btc_address,
                input,
                output,
                max_gas_fee,
                chain_specific_data,
            } => {
                require!(
                    !self.pa_is_paused(PUBLIC_WITHDRAW_FEATURE.to_string())
                        || self.acl_has_role(Role::TrustedWithdrawSender.into(), sender_id.clone()),
                    "Withdraw sender is not allowed"
                );

                self.ft_on_transfer_withdraw_chain_specific(
                    sender_id,
                    amount,
                    target_btc_address,
                    input,
                    output,
                    max_gas_fee,
                    chain_specific_data,
                )
            }
        }
    }
}

impl Contract {
    pub(crate) fn create_btc_pending_info(
        &mut self,
        sender_id: AccountId,
        amount: u128,
        target_btc_address: String,
        mut psbt: PsbtWrapper,
        max_gas_fee: Option<U128>,
    ) {
        let (utxo_storage_keys, vutxos) = self.generate_vutxos(&mut psbt);
        let max_pending = self.get_max_pending_sign_txs(&sender_id);
        let account = self.internal_unwrap_or_create_mut_account(&sender_id);
        require!(
            account.pending_sign_count() < max_pending,
            "Too many pending sign transactions"
        );

        let withdraw_change_address_script_pubkey =
            self.internal_config().get_change_script_pubkey();
        let withdraw_fee = self.internal_config().withdraw_bridge_fee.get_fee(amount);
        let (actual_received_amount, gas_fee) = self.check_withdraw_psbt_valid(
            target_btc_address.clone(),
            &withdraw_change_address_script_pubkey,
            &psbt,
            &vutxos,
            amount,
            withdraw_fee,
            max_gas_fee,
        );

        // Signatures do not change the ID of a transaction that spends the committee's coins,
        // so the unsigned transaction is all this contract needs to verify it later.
        let committee_tx = psbt.committee_tx_bytes();
        let by_committee = committee_tx.is_some();
        let (stage, need_signature_num) = if by_committee {
            (PendingInfoStage::PendingVerify, 0)
        } else {
            (PendingInfoStage::PendingSign, psbt.get_input_num())
        };
        let psbt_hex = psbt.serialize();
        let expiry_height = psbt.get_expiry_height();
        let btc_pending_id = psbt.get_pending_id();
        let btc_pending_info = BTCPendingInfo {
            account_id: sender_id.clone(),
            btc_pending_id: btc_pending_id.clone(),
            transfer_amount: amount,
            actual_received_amount,
            withdraw_fee,
            gas_fee,
            burn_amount: actual_received_amount + gas_fee,
            psbt_hex,
            vutxos,
            signatures: vec![None; need_signature_num],
            tx_bytes_with_sign: committee_tx,
            create_time_sec: nano_to_sec(env::block_timestamp()),
            last_sign_time_sec: 0,
            state: PendingInfoState::WithdrawOriginal(OriginalState {
                stage,
                max_gas_fee: gas_fee,
                last_rbf_time_sec: None,
                cancel_rbf_reserved: None,
            }),
        };
        require!(
            self.data_mut()
                .btc_pending_infos
                .insert(btc_pending_id.clone(), btc_pending_info.into())
                .is_none(),
            "pending info already exist"
        );
        self.file_pending_id(&sender_id, &btc_pending_id, by_committee);
        Event::UtxoRemoved { utxo_storage_keys }.emit();
        Event::GenerateBtcPendingInfo {
            account_id: &sender_id,
            btc_pending_id: &btc_pending_id,
            expiry_height,
        }
        .emit();
    }
}
