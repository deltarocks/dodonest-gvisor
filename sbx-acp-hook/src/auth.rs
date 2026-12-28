use std::path::Path;

use bifrostlink::hello::Methods;
use bifrostlink_noise::method::Initiator;
use bifrostlink_noise::{KeyPair, PublicKey};

use crate::secret::{SecretError, read_noise_key_file};

#[derive(Clone)]
pub enum ClientAuth {
    Noise {
        client: KeyPair,
        server_public: PublicKey,
    },
}

impl ClientAuth {
    pub fn from_key_file(path: &Path) -> Result<Self, SecretError> {
        let (client_secret, server_public) = read_noise_key_file(path)?;
        Ok(Self::Noise {
            client: KeyPair::from_secret(client_secret),
            server_public,
        })
    }

    pub fn methods(&self) -> Methods {
        match self {
            ClientAuth::Noise {
                client,
                server_public,
            } => Methods::new().method(Initiator::new(client.clone(), *server_public)),
        }
    }
}
