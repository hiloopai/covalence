//! Native convenience for an untrusted exact-definition conversion planner.
//! No registry handler or machine result is an inference rule.

use crate::{KernelSession, Receipt, Result, Sequent, Tm, Value, invalid, require};
use covalence_math_hol::nat_foundation::{
    arithmetic,
    evaluation::{ConversionCertificates, ConversionPlan},
};

impl KernelSession {
    /// Convert bounded unary new-Nat addition/multiplication through ordinary
    /// checked laws. Authenticate the actual input types/definitions, replay
    /// all universal premises, then compare the complete emitted judgment.
    /// Fresh replay of the receipt requires no planner or operation registry.
    pub fn nat_conversion(
        &mut self,
        source: &Value,
        claims: &ConversionCertificates,
        maximum: usize,
    ) -> Result<Receipt> {
        let input = self.term(source)?;
        let syntax: serde_json::Value = serde_json::from_str(&input.value().to_json()?)
            .map_err(|error| invalid(format!("conversion syntax: {error}")))?;
        let plan = ConversionPlan::new(&syntax, maximum).ok_or_else(|| {
            invalid("unsupported definition, type, constructor representation or bound")
        })?;
        let statements = arithmetic::expected_theorems();
        for (name, proof) in [
            ("add_zero_right", &claims.add_zero_right),
            ("add_succ_right", &claims.add_succ_right),
            ("mul_zero_right", &claims.mul_zero_right),
            ("mul_succ_right", &claims.mul_succ_right),
        ] {
            let expected = &statements
                .iter()
                .find(|(law, _)| law == name)
                .expect("fixed conversion premise")
                .1;
            let expected = self.term(&Value::from_json(&expected.to_string())?)?;
            let actual = self.replay(&proof.parse()?)?;
            require(
                actual.judgment
                    == Sequent {
                        lhs: Tm::truth(),
                        rhs: expected,
                    }
                    .value(),
                format!("conversion premise {name} differs from the full checked law"),
            )?;
        }
        let conversion = plan.write(claims, |certificate| {
            self.submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        })?;
        let output = self.term(&Value::from_json(&conversion.result.to_string())?)?;
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: Tm::eq(vec![input, output])?,
        }
        .value();
        let receipt = self.replay(&conversion.proof.parse()?)?;
        require(
            receipt.judgment == expected,
            "conversion result differs from its full checked equation",
        )?;
        Ok(receipt)
    }
}
