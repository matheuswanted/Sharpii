namespace Xunit.Shapes.Derived;

public class DerivedTests
{
    [QuickFact]
    public void Quick() { }

    [VeryQuickFact]
    public void Very_Quick() { }

    [QuickTheory]
    [InlineData(1)]
    public void Quick_Theory(int number) { }

    [Xunit.Shapes.QuickFact]
    public void Quick_Qualified() { }
}
