//! Field deserializers for partial updates. Pair with serde(default).
use serde::{Deserialize, Deserializer};

/// Missing key => None, explicit null => Some(None).
pub fn nullable<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A supplied value must deserialize as T, including when it is null.
pub fn value<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::{from_value, json, to_value};
    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Update {
        #[serde(
            default,
            deserialize_with = "super::nullable",
            skip_serializing_if = "Option::is_none"
        )]
        flag: Option<Option<bool>>,
        #[serde(
            default,
            deserialize_with = "super::value",
            skip_serializing_if = "Option::is_none"
        )]
        required: Option<bool>,
    }
    #[test]
    fn different_update_intents_survive_roundtrip() {
        for body in [
            json!({}),
            json!({"flag":null}),
            json!({"flag":false}),
            json!({"flag":true,"required":false}),
        ] {
            let update = from_value::<Update>(body.clone()).unwrap();
            assert_eq!(to_value(update).unwrap(), body);
        }
        for body in [
            json!({"required":null}),
            json!({"flag":"true"}),
            json!({"other":true}),
        ] {
            assert!(from_value::<Update>(body).is_err());
        }
    }
}
