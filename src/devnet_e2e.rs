//! Devnet E2E test for NodeFi Vault using Anchor 0.31.1 and Solana 2.1.x
//!
//! Run manually against devnet (requires funded wallet):
//!   ANCHOR_PROVIDER_URL=https://api.devnet.solana.com \
//!   ANCHOR_WALLET=%USERPROFILE%/.config/solana/id.json \
//!   cargo test -p integration-tests devnet_full_flow -- --ignored --nocapture

use anchor_lang::{ToAccountMetas, AccountDeserialize};
use nodefi_vault::{self, accounts, ID as VAULT_PID};
use solana_client::rpc_client::RpcClient;
use solana_sdk::signature::{read_keypair_file, Keypair, Signer};
use solana_sdk::{pubkey::Pubkey, system_instruction, transaction::Transaction, commitment_config::CommitmentConfig};
use solana_program::{hash::hash as solana_hash};
use spl_associated_token_account::get_associated_token_address;
use spl_associated_token_account::instruction::create_associated_token_account;
use spl_token::instruction as token_ix;
use spl_token::state::{Account as TokenAccount, Mint};

fn get_client_and_payer() -> (RpcClient, Keypair) {
    let url = std::env::var("ANCHOR_PROVIDER_URL").unwrap_or_else(|_| "https://api.devnet.solana.com".to_string());
    let wallet_path = std::env::var("ANCHOR_WALLET")
        .or_else(|_| std::env::var("SOLANA_WALLET"))
        .unwrap_or_else(|_| {
            let home = dirs::home_dir().expect("home dir");
            home.join(".config/solana/id.json").to_string_lossy().to_string()
        });
    let payer = read_keypair_file(&wallet_path).expect("read keypair file");
    let client = RpcClient::new_with_commitment(url, CommitmentConfig::confirmed());
    (client, payer)
}

fn get_latest_blockhash(client: &RpcClient) -> solana_sdk::hash::Hash {
    client.get_latest_blockhash().expect("latest blockhash")
}

fn send_tx(client: &RpcClient, tx: &Transaction) {
    client.send_and_confirm_transaction(tx).expect("send tx");
}

fn create_mint(client: &RpcClient, payer: &Keypair, decimals: u8, mint_authority: Pubkey) -> Pubkey {
    let mint = Keypair::new();
    let rent = client.get_minimum_balance_for_rent_exemption(Mint::LEN).unwrap();
    let blockhash = get_latest_blockhash(client);
    let tx = Transaction::new_signed_with_payer(
        &[
            system_instruction::create_account(
                &payer.pubkey(),
                &mint.pubkey(),
                rent,
                Mint::LEN as u64,
                &spl_token::ID,
            ),
            token_ix::initialize_mint(
                &spl_token::ID,
                &mint.pubkey(),
                &mint_authority,
                None,
                decimals,
            ).unwrap(),
        ],
        Some(&payer.pubkey()),
        &[payer, &mint],
        blockhash,
    );
    send_tx(client, &tx);
    mint.pubkey()
}

fn create_ata(client: &RpcClient, payer: &Keypair, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    let ata = get_associated_token_address(owner, mint);
    let blockhash = get_latest_blockhash(client);
    let tx = Transaction::new_signed_with_payer(
        &[create_associated_token_account(
            &payer.pubkey(),
            owner,
            mint,
            &spl_token::ID,
        )],
        Some(&payer.pubkey()),
        &[payer],
        blockhash,
    );
    let _ = client.send_and_confirm_transaction(&tx);
    ata
}

fn mint_to(client: &RpcClient, payer: &Keypair, mint: &Pubkey, dst: &Pubkey, amount: u64) {
    let blockhash = get_latest_blockhash(client);
    let tx = Transaction::new_signed_with_payer(
        &[token_ix::mint_to(
            &spl_token::ID,
            mint,
            dst,
            &payer.pubkey(),
            &[],
            amount,
        ).unwrap()],
        Some(&payer.pubkey()),
        &[payer],
        blockhash,
    );
    send_tx(client, &tx);
}

fn get_token_balance(client: &RpcClient, ata: &Pubkey) -> u64 {
    let acc = client.get_account(ata).expect("get ata");
    let ta = TokenAccount::unpack_from_slice(&acc.data).expect("unpack TA");
    ta.amount
}

#[test]
#[ignore]
fn devnet_full_flow() {
    let (client, payer) = get_client_and_payer();

    let reward_rate: u64 = 500; // 5% APR in bps
    let stake_amount: u64 = 5_000_000_000; // 5 tokens
    let withdraw_amount: u64 = 2_000_000_000; // 2 tokens

    // Derive vault and authority based on staking mint
    let staking_mint = create_mint(&client, &payer, 9, payer.pubkey());
    let (vault_pda, _) = Pubkey::find_program_address(&[b"vault", staking_mint.as_ref()], &VAULT_PID);
    let (vault_authority_pda, _) = Pubkey::find_program_address(&[b"vault-authority", vault_pda.as_ref()], &VAULT_PID);

    // Receipt mint authority is the vault_authority PDA
    let stsol_mint = create_mint(&client, &payer, 9, vault_authority_pda);

    // ATAs
    let user_token_ata = create_ata(&client, &payer, &staking_mint, &payer.pubkey());
    let vault_token_ata = create_ata(&client, &payer, &staking_mint, &vault_pda);
    let reward_vault_ata = create_ata(&client, &payer, &staking_mint, &vault_pda);
    let user_stsol_ata = create_ata(&client, &payer, &stsol_mint, &payer.pubkey());

    // Mint initial balances
    mint_to(&client, &payer, &staking_mint, &user_token_ata, stake_amount * 2);
    mint_to(&client, &payer, &staking_mint, &reward_vault_ata, stake_amount);

    // Initialize vault
    let blockhash = get_latest_blockhash(&client);
    let init_accs = accounts::InitializeVault {
        vault: vault_pda,
        payer: payer.pubkey(),
        token_mint: staking_mint,
        reward_vault: reward_vault_ata,
        token_program: spl_token::ID,
        system_program: solana_sdk::system_program::ID,
        rent: solana_program::sysvar::rent::ID,
    };
    let mut init_data = Vec::new();
    init_data.extend_from_slice(&solana_hash(b"global:initialize_vault").to_bytes()[..8]);
    init_data.extend_from_slice(&reward_rate.to_le_bytes());
    let init_ix = solana_sdk::instruction::Instruction { program_id: VAULT_PID, accounts: init_accs.to_account_metas(None), data: init_data };
    let init_tx = Transaction::new_signed_with_payer(&[init_ix], Some(&payer.pubkey()), &[&payer], blockhash);
    send_tx(&client, &init_tx);

    // Stake
    let (user_stake_pda, _) = Pubkey::find_program_address(&[b"user-stake", payer.pubkey().as_ref(), vault_pda.as_ref()], &VAULT_PID);
    let blockhash = get_latest_blockhash(&client);
    let stake_accs = accounts::StakeTokens {
        vault: vault_pda,
        vault_authority: vault_authority_pda,
        user: payer.pubkey(),
        user_token_account: user_token_ata,
        user_stake: user_stake_pda,
        vault_token_account: vault_token_ata,
        stsol_mint: stsol_mint,
        user_stsol_account: user_stsol_ata,
        token_program: spl_token::ID,
        system_program: solana_sdk::system_program::ID,
        rent: solana_program::sysvar::rent::ID,
    };
    let mut stake_data = Vec::new();
    stake_data.extend_from_slice(&solana_hash(b"global:stake_tokens").to_bytes()[..8]);
    stake_data.extend_from_slice(&stake_amount.to_le_bytes());
    let stake_ix = solana_sdk::instruction::Instruction { program_id: VAULT_PID, accounts: stake_accs.to_account_metas(None), data: stake_data };
    let stake_tx = Transaction::new_signed_with_payer(&[stake_ix], Some(&payer.pubkey()), &[&payer], blockhash);
    send_tx(&client, &stake_tx);

    // Claim rewards
    let blockhash = get_latest_blockhash(&client);
    let claim_accs = accounts::ClaimRewards { vault: vault_pda, user: payer.pubkey(), user_stake: user_stake_pda, user_reward_token_account: user_token_ata, reward_vault: reward_vault_ata, token_program: spl_token::ID };
    let mut claim_data = Vec::new();
    claim_data.extend_from_slice(&solana_hash(b"global:claim_rewards").to_bytes()[..8]);
    let pre_claim = get_token_balance(&client, &user_token_ata);
    let claim_ix = solana_sdk::instruction::Instruction { program_id: VAULT_PID, accounts: claim_accs.to_account_metas(None), data: claim_data };
    let claim_tx = Transaction::new_signed_with_payer(&[claim_ix], Some(&payer.pubkey()), &[&payer], blockhash);
    send_tx(&client, &claim_tx);
    let post_claim = get_token_balance(&client, &user_token_ata);
    assert!(post_claim >= pre_claim);

    // Withdraw
    let blockhash = get_latest_blockhash(&client);
    let withdraw_accs = accounts::WithdrawTokens { vault: vault_pda, user: payer.pubkey(), user_stake: user_stake_pda, user_token_account: user_token_ata, vault_token_account: vault_token_ata, stsol_mint: stsol_mint, user_stsol_account: user_stsol_ata, token_program: spl_token::ID };
    let mut withdraw_data = Vec::new();
    withdraw_data.extend_from_slice(&solana_hash(b"global:withdraw_tokens").to_bytes()[..8]);
    withdraw_data.extend_from_slice(&(withdraw_amount as u64).to_le_bytes());
    let withdraw_ix = solana_sdk::instruction::Instruction { program_id: VAULT_PID, accounts: withdraw_accs.to_account_metas(None), data: withdraw_data };
    let withdraw_tx = Transaction::new_signed_with_payer(&[withdraw_ix], Some(&payer.pubkey()), &[&payer], blockhash);
    send_tx(&client, &withdraw_tx);
}
