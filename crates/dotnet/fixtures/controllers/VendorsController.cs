using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Common;
using VendorSmart.Core.Common.Responses;
using VendorSmart.Core.Vendors.Repositories;
using VendorSmart.Core.Vendors.UseCases;
using VendorSmart.Core.Vendors.UseCases.CommunityRelationships.CommandHandlers;
using VendorSmart.Core.Vendors.UseCases.CommunityRelationships.QueryHandlers;
using VendorSmart.Core.Vendors.UseCases.Contacts;
using VendorSmart.Core.Vendors.UseCases.NonStandardVendors;
using VendorSmart.Core.Vendors.UseCases.Onboarding;
using VendorSmart.Core.Vendors.UseCases.VendorManagement;
using VendorSmart.Core.Vendors.UseCases.VendorSearch;

namespace VendorSmart.Core.Vendors.Endpoints;

[Route("api/v1/vendors")]
[ApiController]
[Authorize]
public class VendorsController(
    VendorLookupQueryHandler vendorLookupQueryHandler,
    VendorListQueryHandler vendorListQueryHandler,
    AuthorizationStore authorizationStore,
    VendorContactListQueryHandler vendorContactListQueryHandler,
    VendorContactCrudHandler contactCrudHandler,
    VendorEventsHandler vendorEventsHandler,
    VendorAddressListQueryHandler vendorAddressListQueryHandler,
    IVendorRepository vendorRepository,
    GetComplianceStatusQueryHandler getComplianceStatusQueryHandler,
    DeleteCommunityRelationshipsCommandHandler deleteCommunityRelationshipsCommandHandler,
    CreateVendorHandler createVendorHandler)
    : ControllerBase
{
    private readonly VendorLookupQueryHandler _vendorLookupQueryHandler = vendorLookupQueryHandler;
    private readonly VendorListQueryHandler _vendorListQueryHandler = vendorListQueryHandler;
    private readonly AuthorizationStore _authorizationStore = authorizationStore;
    private readonly VendorContactListQueryHandler _vendorContactListQueryHandler = vendorContactListQueryHandler;
    private readonly VendorContactCrudHandler _contactCrudHandler = contactCrudHandler;
    private readonly VendorEventsHandler _vendorEventsHandler = vendorEventsHandler;
    private readonly VendorAddressListQueryHandler _vendorAddressListQueryHandler = vendorAddressListQueryHandler;
    private readonly IVendorRepository _vendorRepository = vendorRepository;
    private readonly GetComplianceStatusQueryHandler _getComplianceStatusQueryHandler = getComplianceStatusQueryHandler;
    private readonly DeleteCommunityRelationshipsCommandHandler _deleteCommunityRelationshipsCommandHandler = deleteCommunityRelationshipsCommandHandler;
    private readonly CreateVendorHandler _createVendorHandler = createVendorHandler;

    [HttpGet]
    [AllowAnonymous]
    [ProducesResponseType(typeof(Page<VendorListView>), 200)]
    [Obsolete("Use /api/v2/vendors endpoint instead.")]
    public async Task<VsApiResult<Page<VendorListView>>> GetVendors([FromQuery] VendorListQuery query)
    {
        var vendorsResult = await _vendorListQueryHandler.Execute(query);

        if (_authorizationStore.IsAdmin() || _authorizationStore.IsManager())
        {
            return vendorsResult;
        }

        return vendorsResult.Map(v => new VendorListView {
            CompanyId = v.CompanyId,
            Uuid = v.Uuid,
            Name = v.Name,
            LogoUrl = v.LogoUrl,
            ServiceCategories = v.ServiceCategories,
            Rating = v.Rating,
            Website = v.Website
        });
    }

    [HttpGet("{vendorUuid:guid}")]
    [AllowAnonymous]
    [ProducesResponseType(typeof(VendorDetailsView), 200)]
    public async Task<VsApiResult<VendorDetailsView>> GetVendor(
        [FromRoute] Guid vendorUuid,
        [FromServices] VendorQueryHandler vendorQueryHandler)
    {
        return await vendorQueryHandler.Execute(vendorUuid);
    }

    [HttpGet("{vendorCompanyId:long}")]
    [AllowAnonymous]
    [ProducesResponseType(typeof(VendorDetailsView), 200)]
    public async Task<VsApiResult<VendorDetailsView>> GetVendor([FromRoute] long vendorCompanyId, [FromServices] VendorQueryHandler vendorQueryHandler)
    {
        return await vendorQueryHandler.Execute(vendorCompanyId);
    }

    [HttpGet("lookup")]
    [Authorize]
    [ProducesResponseType(typeof(Page<VendorLookupView>), 200)]
    public async Task<VsApiResult<Page<VendorLookupView>>> LookupVendors([FromQuery] LookupVendorsQuery query)
    {
        return await _vendorLookupQueryHandler.Execute(query);
    }

    [HttpGet("{vendorUuid:guid}/addresses")]
    [Authorize]
    [ProducesResponseType(typeof(ListView<VendorAddressView>), 200)]
    public async Task<VsApiResult<ListView<VendorAddressView>>> GetVendorAddresses(Guid vendorUuid)
    {
        return await _vendorAddressListQueryHandler.Execute(vendorUuid);
    }

    [HttpGet("{vendorUuid:guid}/contacts")]
    [Authorize]
    [ProducesResponseType(typeof(ListView<VendorContactView>), 200)]
    public async Task<VsApiResult<ListView<VendorContactView>>> GetVendorContacts(
        Guid vendorUuid,
        [FromQuery] ListVendorContactsQuery query)
    {
        return await _vendorContactListQueryHandler.Execute(vendorUuid, query);
    }

    [HttpPost("{vendorUuid:guid}/contacts")]
    [Authorize]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> PostVendorContact(Guid vendorUuid, VendorContactDto contact)
    {
        var command = new CreateVendorContactCommand {
            UserId = _authorizationStore.CurrentUserId.Value,
            UserName = _authorizationStore.CurrentUserFirstName,
            VendorUuid = vendorUuid,
            Contact = contact
        };
        return await _contactCrudHandler.ExecuteAsync(command);
    }

    [HttpPut("{vendorUuid:guid}/contacts")]
    [Authorize]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> PutVendorContacts(Guid vendorUuid, List<VendorContactDto> contacts)
    {
        var command = new UpdateVendorContactsCommand {
            VendorUuid = vendorUuid,
            Contacts = contacts
        };
        return await _contactCrudHandler.ExecuteAsync(command);
    }

    [HttpDelete("{vendorUuid:guid}/contacts/{contactUuid:guid}")]
    [Authorize]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteVendorContact(Guid vendorUuid, Guid contactUuid)
    {
        var command = new DeleteVendorContactCommand {
            VendorUuid = vendorUuid,
            ContactUuid = contactUuid
        };
        return await _contactCrudHandler.ExecuteAsync(command);
    }

    [HttpPut("{vendorUuid:guid}/contacts/{contactUuid:guid}")]
    [Authorize]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateVendorContact(Guid vendorUuid, Guid contactUuid, VendorContactDto contact)
    {
        var command = new UpdateVendorContactCommand {
            VendorUuid = vendorUuid,
            ContactUuid = contactUuid,
            Contact = contact
        };
        return await _contactCrudHandler.ExecuteAsync(command);
    }

    [HttpGet()]
    [Authorize]
    [Route("{id:guid}/management-companies")]
    [ProducesResponseType(typeof(List<ManagementCompanyView>), 200)]
    public async Task<VsApiResult<List<ManagementCompanyView>>> GetVendorManagementCompanies(
        [FromServices] ManagementCompanyQueryHandler handler,
        [FromRoute] Guid id)
    {
        return await handler.Execute(id);
    }

    [HttpPost()]
    [Route("leads")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> CreateLead([FromBody] Lead lead)
    {
        var vendor = await _vendorRepository.GetByVendorUuid(lead.VendorUuid);
        var leadFound = new VendorAssociaLeadFound() {
            Name = lead.Name,
            VendorUuid = lead.VendorUuid,
            MasterVendorUuid = lead.MasterVendorUuid,
            CompositionId = vendor.CompanyId
        };

        var contact = lead.Contacts.FirstOrDefault();
        if (contact is not null)
        {
            leadFound.ContactType = contact.Type;
            leadFound.FullName = contact.FullName;
            leadFound.Email = contact.Email;
            leadFound.PhoneNumber = contact.PhoneNumber;
        }

        var address = lead.Adresses.FirstOrDefault();
        if (address is not null)
        {
            leadFound.AddressType = address.Type;
            leadFound.AddressLine1 = address.AddressLine1;
            leadFound.AddressLine2 = address.AddressLine2;
            leadFound.Reference = address.Reference;
            leadFound.City = address.City;
            leadFound.State = address.State;
            leadFound.ZipCode = address.ZipCode;
            leadFound.CountryCode = address.CountryCode;
        }

        return await _vendorEventsHandler.Execute(leadFound);
    }

    [HttpGet]
    [Route("{vendorUuid:guid}/management-companies/{managementCompanyId}/compliance-status")]
    public async Task<VsApiResult<ComplianceStatusView>> GetComplianceStatus([FromRoute] Guid vendorUuid, [FromRoute] long managementCompanyId)
    {
        return await _getComplianceStatusQueryHandler.Execute(vendorUuid, managementCompanyId);
    }

    [HttpDelete]
    [Route("{vendorUuid:guid}/community-relationships")]
    public async Task<VsApiResult<DeleteCommunityRelationshipsResponse>> DeleteCommunityRelationships([FromRoute] Guid vendorUuid)
    {
        return await _deleteCommunityRelationshipsCommandHandler.Execute(vendorUuid);
    }

    [HttpPost]
    [ProducesResponseType(201)]
    [Authorize(Policy = AuthorizationPolicies.VendorOrAdmin)]
    public async Task<VsApiResult<CreateVendorResponse>> CreateVendor([FromBody] CreateVendorCommand command)
    {
        return await _createVendorHandler.ExecuteAsync(command);
    }

    [HttpPost("non-standard")]
    [Authorize]
    [ProducesResponseType(typeof(CreateNonStandardVendorResponse), 201)]
    [Obsolete("Use POST api/v1/non-standard-vendor-requests instead.")]
    public async Task<VsApiResult<CreateNonStandardVendorResponse>> CreateNonStandardVendor(
        [FromServices] CreateNonStandardVendorHandler handler,
        [FromBody] CreateNonStandardVendorCommand command)
    {
        return await handler.ExecuteAsync(command);
    }

    [HttpPatch("{vendorUuid:guid}")]
    [Authorize(Policy = AuthorizationPolicies.VendorOrAdmin)]
    public async Task<VsApiResult<None>> PatchVendor(
        [FromServices] UpdateVendorHandler handler,
        [FromBody] UpdateVendorCommand command,
        [FromRoute] Guid vendorUuid)
    {
        return await handler.ExecuteAsync(vendorUuid, command);
    }

    [HttpDelete("{vendorUuid:guid}")]
    [Authorize(Policy = AuthorizationPolicies.Admin)]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteUnregisteredVendor(
        [FromServices] DeleteUnregisteredVendorHandler handler,
        [FromRoute] Guid vendorUuid)
    {
        return await handler.ExecuteAsync(vendorUuid);
    }

    [HttpGet("{vendorUuid:guid}/management-companies/{managementCompanyId}/working-relationships")]
    public async Task<VsApiResult<VendorWorkRelationshipView>> GetVendorWorkingRelationship(
        [FromServices] VendorWorkingRelationshipQueryHandler handler,
        [FromRoute] Guid vendorUuid,
        [FromRoute] long managementCompanyId)
    {
        return await handler.ExecuteAsync(vendorUuid, managementCompanyId);
    }

    [HttpGet("{vendorUuid:guid}/community-relationships")]
    public async Task<VsApiResult<Page<CommunityRelationshipByVendorResponse>>> GetVendorCommunityRelationships(
        [FromServices] GetCommunityRelationshipsByVendorQueryHandler handler,
        [FromRoute] Guid vendorUuid,
        [FromQuery] GetVendorCommunityRelationshipsByVendorQuery query)
    {
        query.VendorUuid = vendorUuid;
        return await handler.Execute(query);
    }

    [HttpPost("{vendorUuid:guid}/registration")]
    [Authorize(Policy = AuthorizationPolicies.VendorOrAdmin)]
    [ProducesResponseType(typeof(CreateVendorRegistrationResponse), 200)]
    public async Task<VsApiResult<CreateVendorRegistrationResponse>> CompleteVendorRegistration(
        Guid vendorUuid,
        [FromServices] CreateVendorRegistrationCommandHandler handler,
        [FromBody] CreateVendorRegistrationCommand command)
    {
        return await handler.Execute(vendorUuid, command);
    }
}
