using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Billing.Repositories;
using VendorSmart.Core.Common;
using VendorSmart.Core.Vetting.UseCases.ComplianceDocuments;
using VendorSmart.Core.Vetting.UseCases.VendorDocumentRequirements;

namespace VendorSmart.Core.Vetting.Endpoints;

[Route("api/v1/vendors/{vendorUuid:guid}/compliance-documents")]
[ApiController]
[Authorize]
public class VendorComplianceDocumentsController(IVendorRepository vendorRepository, AuthorizationStore authorizationStore) : ControllerBase
{
    private readonly IVendorRepository _vendorRepository = vendorRepository;
    private readonly AuthorizationStore _authorizationStore = authorizationStore;

    [HttpPost]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> AddComplianceDocuments(
        [FromRoute] Guid vendorUuid,
        [FromBody] UploadComplianceDocumentsCommand command,
        [FromServices] UploadComplianceDocumentCommandHandler handler)
    {
        var authError = await Authorize(vendorUuid);
        if (authError != null)
        {
            return authError;
        }
        return await handler.Execute(vendorUuid, command);
    }

    [HttpGet]
    [ProducesResponseType(typeof(List<VendorDocumentRequirementView>), 200)]
    public async Task<VsApiResult<List<VendorDocumentRequirementView>>> ListComplianceDocuments(
        [FromServices] ListDocumentRequirementsForVendorQueryHandler listCriteriaQueryHandler,
        [FromRoute] Guid vendorUuid,
        [FromQuery] ListDocumentRequirementsForVendorQuery query)
    {
        var authError = await Authorize(vendorUuid);
        if (authError != null)
        {
            return authError;
        }
        return await listCriteriaQueryHandler.Handle(vendorUuid, query);
    }

    [HttpGet("{documentId:long}")]
    [ProducesResponseType(typeof(List<ComplianceDocumentView>), 200)]
    public async Task<VsApiResult<ComplianceDocumentView>> GetComplianceDocument(
        [FromServices] GetComplianceDocumentQueryHandler handler,
        [FromRoute] Guid vendorUuid,
        [FromRoute] long documentId)
    {
        var authError = await Authorize(vendorUuid);
        if (authError != null)
        {
            return authError;
        }
        return await handler.Handle(documentId);
    }

    private async Task<Error> Authorize(Guid vendorUuid)
    {
        var canAccess = _authorizationStore.IsAdmin()
                        || _authorizationStore.RoleContexts.Any(rc =>
                            rc.Context?.Type == ContextType.Vendor && rc.Context?.Uuid == vendorUuid)
                        || await IsVendorOwner(vendorUuid);
        if (!canAccess)
        {
            return Errors.Forbidden("You do not have permission to access this resource.");
        }
        return null;
    }
    private async Task<bool> IsVendorOwner(Guid vendorUuid)
    {
        var vendor = await _vendorRepository.GetByUuid(vendorUuid);

        return vendor?.OwnerId == _authorizationStore.CurrentUserId;
    }
}
