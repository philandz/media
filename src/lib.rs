// tonic::Status is large; allow result_large_err across the crate
#![allow(clippy::result_large_err)]

pub mod pb {
    pub mod common {
        pub mod base {
            tonic::include_proto!("common.base");
        }
    }
    pub mod service {
        pub mod media {
            tonic::include_proto!("service.media");
        }
        pub mod identity {
            tonic::include_proto!("service.identity");
        }
        pub mod budget {
            tonic::include_proto!("service.budget");
        }
    }
    pub mod shared {
        pub mod media {
            tonic::include_proto!("shared.media");
        }
        pub mod organization {
            tonic::include_proto!("shared.organization");
        }
        pub mod user {
            tonic::include_proto!("shared.user");
        }
    }
}

pub mod handler;
pub mod manager;
